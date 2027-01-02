//! Physical vertex streams and color/coverage pipeline construction.
use super::super::{
    canvas,
    geometry::{normal_vertex_layout, trail_vertex_layout, vertex_layout},
    meshes,
    multi_mesh::MULTI_MESH_VERTEX_BUFFERS,
    skin,
};
use super::{DrawPipelineKey, DrawTarget, LightingTier, PipelineAlpha, PipelineKey, Projection};

pub(super) fn create_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    key: PipelineKey,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    vertex: Option<&wgpu::ShaderModule>,
) -> wgpu::RenderPipeline {
    let mask = (key.alpha == PipelineAlpha::Mask).then_some(("nara_alpha_masked", 1.0));
    let surface_premultiplied = key.lighting_tier != LightingTier::Unlit
        && (matches!(key.projection, Projection::Dynamic(_))
            || key.premultiplied_texture
            || key.alpha == PipelineAlpha::Blend(nara_asset::BlendMode::Premultiplied))
        && key.alpha.is_blended();
    let mut constants = [("", 0.0); 3];
    let mut constant_count = 0;
    for constant in [
        mask,
        key.premultiplied_texture
            .then_some(("nara_premultiplied_texture", 1.0)),
        surface_premultiplied.then_some(("nara_surface_premultiplied", 1.0)),
    ]
    .into_iter()
    .flatten()
    {
        constants[constant_count] = constant;
        constant_count += 1;
    }
    let buffers = key.vertex_buffers(CutoffMode::for_backend(device.adapter_info().backend));
    nara_render_core::gpu::GpuContext::create_render_pipeline(
        device,
        &wgpu::RenderPipelineDescriptor {
            label: Some("nara_sprite_tile"),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: vertex.unwrap_or(shader),
                entry_point: Some(match key.projection {
                    Projection::Mesh | Projection::SkinnedMesh => "vs_mesh",
                    Projection::Clip | Projection::Trail => "vs_main",
                    Projection::TileImmediate | Projection::TileUniform => "vs_tile",
                    Projection::MultiMesh => "vs_multi_mesh",
                    Projection::Dynamic(_) => "vs_dynamic",
                    Projection::Particles => "vs_particle",
                }),
                compilation_options: Default::default(),
                buffers: &buffers,
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: key
                .stencil
                .map(|format| canvas::stencil_state(format, false)),
            multisample: wgpu::MultisampleState {
                count: key.sample_count,
                ..Default::default()
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some(
                    match (key.normal_mapped && key.target.coverage_only, key.alpha) {
                        (true, PipelineAlpha::Opaque) => "fs_coverage_opaque",
                        (true, _) => "fs_coverage_main",
                        (false, PipelineAlpha::Opaque) => "fs_opaque",
                        (false, _) => "fs_main",
                    },
                ),
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &constants[..constant_count],
                    ..Default::default()
                },
                targets: &[Some(wgpu::ColorTargetState {
                    format: key.target.format,
                    blend: key.blend(),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache,
        },
    )
}

impl PipelineKey {
    pub(super) fn vertex_buffers(
        self,
        cutoff: CutoffMode,
    ) -> Vec<Option<wgpu::VertexBufferLayout<'static>>> {
        let cutoff = Some(cutoff.layout(self.projection));
        match self.projection {
            Projection::Mesh | Projection::SkinnedMesh => {
                let [vertex, transform] = if self.projection == Projection::Mesh {
                    meshes::VERTEX_BUFFERS
                } else {
                    skin::VERTEX_BUFFERS
                };
                vec![vertex, transform, cutoff]
            }
            Projection::Dynamic(_) => {
                if self.clip_masked {
                    meshes::dynamic::MASKED_LAYOUTS.to_vec()
                } else {
                    meshes::dynamic::LAYOUTS.to_vec()
                }
            }
            Projection::Particles => vec![],
            Projection::MultiMesh => {
                let [transform, tint, attributes] = MULTI_MESH_VERTEX_BUFFERS;
                vec![transform, tint, attributes, cutoff]
            }
            _ => {
                let layout = if self.projection == Projection::Trail {
                    trail_vertex_layout()
                } else if self.normal_mapped {
                    normal_vertex_layout()
                } else {
                    vertex_layout()
                };
                vec![Some(layout), cutoff]
            }
        }
    }

    fn blend(self) -> Option<wgpu::BlendState> {
        use nara_render_data::DynamicBlend2d;
        use wgpu::BlendFactor;
        let Projection::Dynamic(mode) = self.projection else {
            return blend_state(self.alpha, self.target, self.premultiplied_texture);
        };
        let mut state = blend_state(self.alpha, self.target, true)?;
        // The alpha channel always tracks source-over coverage, including the
        // separate coverage replay used by additive composited lighting.
        match mode {
            DynamicBlend2d::Normal | DynamicBlend2d::Additive => {}
            DynamicBlend2d::Multiply => state.color.src_factor = BlendFactor::Dst,
            DynamicBlend2d::Screen => state.color.dst_factor = BlendFactor::OneMinusSrc,
        }
        Some(state)
    }
}

fn blend_state(
    alpha: PipelineAlpha,
    target: DrawTarget,
    premultiplied_texture: bool,
) -> Option<wgpu::BlendState> {
    use wgpu::{BlendFactor, BlendState};

    let mut blend = match alpha {
        PipelineAlpha::Opaque | PipelineAlpha::Mask => BlendState::REPLACE,
        PipelineAlpha::Blend(mode) => nara_render_core::gpu::material_blend_state(mode),
    };
    if premultiplied_texture && alpha.is_blended() {
        blend.color.src_factor = BlendFactor::One;
    }
    if target.coverage_only {
        blend.color.src_factor = BlendFactor::Zero;
    }
    if target.preserve_alpha {
        blend.alpha.src_factor = BlendFactor::Zero;
        blend.alpha.dst_factor = BlendFactor::One;
    }
    (target.coverage_only || alpha.is_blended()).then_some(blend)
}

use crate::material::AlphaMode;
// Legacy glVertexAttribPointer treats stride zero as tightly packed. Quads
// always issue six vertices, while indexed meshes issue one instance.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::gpu::sprite_tile) enum CutoffMode {
    #[default]
    Constant,
    Gl,
}

impl CutoffMode {
    pub(in crate::gpu::sprite_tile) fn for_backend(backend: wgpu::Backend) -> Self {
        if backend == wgpu::Backend::Gl {
            Self::Gl
        } else {
            Self::Constant
        }
    }

    pub(in crate::gpu::sprite_tile) fn layout(
        self,
        projection: Projection,
    ) -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: if self == Self::Gl { 4 } else { 0 },
            step_mode: if self == Self::Gl && projection.is_mesh() {
                wgpu::VertexStepMode::Instance
            } else {
                wgpu::VertexStepMode::Vertex
            },
            attributes: &wgpu::vertex_attr_array![9 => Float32],
        }
    }

    pub(in crate::gpu::sprite_tile) fn span(self, projection: Projection) -> usize {
        if self == Self::Gl && !projection.is_mesh() {
            6
        } else {
            1
        }
    }

    pub(in crate::gpu::sprite_tile) fn push(
        self,
        values: &mut Vec<f32>,
        key: DrawPipelineKey,
    ) -> u64 {
        let AlphaMode::Mask { cutoff } = key.alpha else {
            return 0;
        };
        let offset = values.len() as u64 * 4;
        values.resize(values.len() + self.span(key.projection), cutoff);
        offset
    }

    // Rebase the transform stream so the GL cutoff always sees instance zero.
    pub(in crate::gpu::sprite_tile) fn mesh_instance(
        self,
        index: u32,
    ) -> (u64, std::ops::Range<u32>) {
        if self == Self::Gl {
            (
                u64::from(index) * size_of::<meshes::MeshInstance>() as u64,
                0..1,
            )
        } else {
            (0, index..index + 1)
        }
    }
}
