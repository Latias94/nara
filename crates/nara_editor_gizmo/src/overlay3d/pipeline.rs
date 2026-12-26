use crate::pipeline::PipelineCache;

use crate::shader::builtin::EDITOR_GIZMO_3D;

use super::geometry::{GridVertex, Vertex};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Stage {
    Grid,
    Visible,
    Occluded,
    OnTop,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PipelineKey {
    color: wgpu::TextureFormat,
    depth: Option<wgpu::TextureFormat>,
    stage: Stage,
}

pub(super) fn cache(device: &wgpu::Device) -> PipelineCache<PipelineKey> {
    PipelineCache::new(device, "nara_editor_overlay_3d", EDITOR_GIZMO_3D)
}

impl PipelineCache<PipelineKey> {
    pub(super) fn get(
        &mut self,
        color: wgpu::TextureFormat,
        depth: Option<wgpu::TextureFormat>,
        stage: Stage,
        pipeline_cache: Option<&wgpu::PipelineCache>,
    ) -> &wgpu::RenderPipeline {
        let key = PipelineKey {
            color,
            depth,
            stage: if depth.is_none() && stage == Stage::OnTop {
                Stage::Visible
            } else {
                stage
            },
        };
        self.variant(key, pipeline_cache, create)
    }
}

fn create(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    key: PipelineKey,
    pipeline_cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let (vertex, fragment, layout, compare) = match key.stage {
        Stage::Grid => (
            "vs_grid",
            "fs_grid",
            GridVertex::LAYOUT,
            wgpu::CompareFunction::GreaterEqual,
        ),
        Stage::Visible => (
            "vs_geometry",
            "fs_visible",
            Vertex::LAYOUT,
            wgpu::CompareFunction::GreaterEqual,
        ),
        Stage::Occluded => (
            "vs_geometry",
            "fs_occluded",
            Vertex::LAYOUT,
            wgpu::CompareFunction::Less,
        ),
        Stage::OnTop => (
            "vs_geometry",
            "fs_visible",
            Vertex::LAYOUT,
            wgpu::CompareFunction::Always,
        ),
    };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_editor_overlay_3d"),
        layout: None,
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(vertex),
            buffers: &[Some(layout)],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: key.color,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: key.depth.map(|format| wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(false),
            depth_compare: Some(compare),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        multiview_mask: None,
        cache: pipeline_cache,
    })
}
