use std::collections::HashMap;

use nara_render_core::shader::builtin::EDITOR_GIZMO_3D;

use super::geometry::{GridVertex, Vertex};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Stage {
    Grid,
    Visible,
    Occluded,
    OnTop,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineKey {
    color: wgpu::TextureFormat,
    depth: Option<wgpu::TextureFormat>,
    stage: Stage,
}

pub(super) struct PipelineCache {
    pub(super) device: wgpu::Device,
    shader: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
}

impl PipelineCache {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_editor_overlay_3d"),
            source: wgpu::ShaderSource::Wgsl(EDITOR_GIZMO_3D.into()),
        });
        Self {
            device: device.clone(),
            shader,
            pipelines: HashMap::new(),
        }
    }

    pub(super) fn get(
        &mut self,
        color: wgpu::TextureFormat,
        depth: Option<wgpu::TextureFormat>,
        stage: Stage,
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
        self.pipelines
            .entry(key)
            .or_insert_with(|| create(&self.device, &self.shader, key))
    }
}

fn create(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    key: PipelineKey,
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
        cache: None,
    })
}
