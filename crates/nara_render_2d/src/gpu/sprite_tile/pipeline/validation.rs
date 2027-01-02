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
pub(super) fn group_count(material: bool, view: bool, surface: bool) -> usize {
    if surface {
        4
    } else if view {
        3
    } else if material {
        2
    } else {
        1
    }
}

// Derive the fixed layouts once, using the wider normal stream and GL cutoff stride.
// Device limits still apply on every selection, including after device recovery.
pub(in crate::gpu) fn forward_supported(
    tier: LightingTier,
    limits: &wgpu::Limits,
    caps: &nara_render_core::gpu::DeviceCapabilityLimits,
) -> bool {
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    use std::sync::LazyLock;

    type Layouts = [(DrawPipelineKey, PipelineRequirements); super::FORWARD_PROJECTIONS.len()];
    fn layouts(tier: LightingTier) -> Layouts {
        super::FORWARD_PROJECTIONS.map(|projection| {
            let mut key = DrawPipelineKey::new(
                (crate::gpu::lighting::SOURCE_FORMAT, false, false),
                crate::material::AlphaMode::Opaque,
                projection,
                false,
            );
            key.normal_mapped = true;
            key.lighting_tier = tier;
            let requirements = key.with_inputs(None, CutoffMode::Gl, |target, groups, vertices| {
                target.requirements(groups).with_vertex_layouts(vertices)
            });
            (key, requirements)
        })
    }
    static TILED: LazyLock<Layouts> = LazyLock::new(|| layouts(LightingTier::Tiled));
    static RASTER: LazyLock<Layouts> = LazyLock::new(|| layouts(LightingTier::Raster));
    let layouts = match tier {
        LightingTier::Tiled => &TILED,
        LightingTier::Raster => &RASTER,
        LightingTier::Unlit => return false,
    };
    layouts.iter().all(|(key, requirements)| {
        key.validate_interface(None, limits).is_ok() && requirements.check(caps).is_ok()
    })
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
            None if matches!(self.projection, Projection::Dynamic(_)) && self.clip_masked => {
                super::super::textures::dynamic_mask_entries().to_vec()
            }
            None => vec![],
        };
        let surface = match self.lighting_tier {
            LightingTier::Unlit => vec![],
            tier => crate::gpu::lighting::normal_entries(tier),
        };
        let groups = [main.as_slice(), &extra, &view, &surface];
        let count = group_count(!extra.is_empty(), !view.is_empty(), !surface.is_empty());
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
        crate::gpu::admission::inter_stage(limits)?;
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
