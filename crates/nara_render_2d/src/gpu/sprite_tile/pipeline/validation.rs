use crate::{material::Material2dDeclaration, sprite_render::batching::PreparedMaterial2d};
use nara_render_core::gpu::WgpuRenderError;

use super::super::view_uniform::VIEW_UNIFORM_BYTES;
use super::{
    CutoffMode, DrawPipelineKey, LightingTier, MULTI_MESH_UNIFORM_BYTES, ParticleViewUniform,
    Projection, material_entries, uniform_layout_entry,
};
use crate::gpu::admission::{blendable, raster};
use nara_render_core::gpu::{GpuContext, PipelineTarget};

pub(in super::super) fn validate_capture(
    material: &PreparedMaterial2d,
) -> Result<(), WgpuRenderError> {
    let declaration = material.binding.generation().declaration();
    let valid = material.binding.uniform_bytes().len()
        == declaration.parameters().byte_size() as usize
        && material.textures.len() == declaration.textures().len()
        && material
            .textures
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0)
        && declaration.textures().iter().all(|texture| {
            material
                .binding
                .textures()
                .get(texture.id())
                .is_some_and(|handle| {
                    material.textures.iter().any(|(binding, image)| {
                        *binding == texture.binding() && image.matches_ref(handle)
                    })
                })
        });
    if valid {
        Ok(())
    } else {
        Err(WgpuRenderError::Validation(format!(
            "material {:?} capture does not match its uniform and texture declarations",
            declaration.id(),
        )))
    }
}

impl Projection {
    pub(in crate::gpu::sprite_tile) fn view_entries(
        self,
        custom: bool,
    ) -> Vec<wgpu::BindGroupLayoutEntry> {
        use wgpu::ShaderStages as S;
        let entry = match self {
            Self::SkinnedMesh => return super::super::skin::skin_entries(custom),
            Self::Particles => {
                uniform_layout_entry(size_of::<ParticleViewUniform>() as u64, S::VERTEX, true)
            }
            Self::MultiMesh => uniform_layout_entry(MULTI_MESH_UNIFORM_BYTES, S::VERTEX, true),
            _ if self.needs_view_uniform(custom) => {
                uniform_layout_entry(VIEW_UNIFORM_BYTES, S::VERTEX_FRAGMENT, false)
            }
            _ => return vec![],
        };
        vec![entry]
    }
}

// Preserve holes in the group index space (e.g. a stock forward draw uses 0 and 3).
pub(super) fn group_count(view: bool, surface: bool) -> usize {
    if surface {
        4
    } else if view {
        3
    } else {
        1
    }
}

impl DrawPipelineKey {
    pub(super) fn with_inputs<R>(
        self,
        material: Option<&Material2dDeclaration>,
        cutoff: CutoffMode,
        check: impl FnOnce(
            PipelineTarget<'_>,
            &[&[wgpu::BindGroupLayoutEntry]],
            &[wgpu::VertexBufferLayout<'_>],
        ) -> R,
    ) -> R {
        let main = super::super::textures::sprite_entries();
        let view = self.projection.view_entries(material.is_some());
        let extra = match material {
            Some(declaration) => material_entries(declaration, self.mesh_displacement),
            None if self.projection == Projection::Particles => {
                super::super::particles::draw_entries().to_vec()
            }
            None => vec![],
        };
        let surface = match self.lighting_tier {
            LightingTier::Unlit => vec![],
            tier => crate::gpu::lighting::normal_entries(tier),
        };
        let groups = [main.as_slice(), &extra, &view, &surface];
        let count = group_count(!view.is_empty(), !surface.is_empty());
        let vertices: Vec<_> = self
            .key(self.targets().0)
            .vertex_buffers(cutoff)
            .into_iter()
            .flatten()
            .collect();
        check(
            raster(&[self.format], self.stencil, self.sample_count),
            &groups[..count],
            &vertices,
        )
    }

    pub(super) fn validate_interface(
        self,
        material: Option<&Material2dDeclaration>,
        limits: &wgpu::Limits,
    ) -> Result<(), WgpuRenderError> {
        if (material.is_some() || matches!(self.projection, Projection::Dynamic(_)))
            && limits.max_inter_stage_shader_variables < 8
        {
            return Err(WgpuRenderError::Capacity(
                "2D material inter-stage variables",
            ));
        }
        let size = material.map_or(0, |m| u64::from(m.parameters().byte_size()).max(4));
        let view = match self.projection {
            Projection::Particles => size_of::<ParticleViewUniform>() as u64,
            Projection::MultiMesh => MULTI_MESH_UNIFORM_BYTES,
            _ if self.projection.needs_view_uniform(material.is_some()) => VIEW_UNIFORM_BYTES,
            _ => 0,
        };
        if size.max(view)
            > limits
                .max_uniform_buffer_binding_size
                .min(limits.max_buffer_size)
        {
            return Err(WgpuRenderError::Capacity("2D draw uniform"));
        }
        Ok(())
    }

    pub(super) fn admit(
        self,
        gpu: &GpuContext,
        material: Option<&Material2dDeclaration>,
    ) -> Result<(), WgpuRenderError> {
        self.validate_interface(material, &gpu.device().limits())?;
        if self.mixed || matches!(self.alpha, crate::material::AlphaMode::Blend(_)) {
            blendable(gpu, self.format)?;
        }
        let cutoff = CutoffMode::for_backend(gpu.device().adapter_info().backend);
        self.with_inputs(material, cutoff, |target, groups, layouts| {
            target.admit_with_vertices(
                gpu,
                if material.is_some() {
                    "nara_material_2d"
                } else {
                    "nara_sprite_tile"
                },
                groups,
                layouts,
            )
        })
    }
}
