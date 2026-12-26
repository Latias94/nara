use std::{collections::HashMap, hash::Hash};

use crate::{geometry::Instance, shader::builtin::EDITOR_GIZMO};

/// A shader and all attachment variants built from it share a single device lifetime.
pub(crate) struct PipelineCache<K> {
    pub(crate) device: wgpu::Device,
    shader: wgpu::ShaderModule,
    pub(super) variants: HashMap<K, wgpu::RenderPipeline>,
}

impl<K: Eq + Hash + Copy> PipelineCache<K> {
    pub(crate) fn new(device: &wgpu::Device, label: &'static str, source: &'static str) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        Self {
            device: device.clone(),
            shader,
            variants: HashMap::new(),
        }
    }

    pub(crate) fn variant(
        &mut self,
        key: K,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        create: impl FnOnce(
            &wgpu::Device,
            &wgpu::ShaderModule,
            K,
            Option<&wgpu::PipelineCache>,
        ) -> wgpu::RenderPipeline,
    ) -> &wgpu::RenderPipeline {
        self.variants
            .entry(key)
            .or_insert_with(|| create(&self.device, &self.shader, key, pipeline_cache))
    }
}

pub(super) fn cache(device: &wgpu::Device) -> PipelineCache<wgpu::TextureFormat> {
    PipelineCache::new(device, "nara_editor_overlay_shader", EDITOR_GIZMO)
}

pub(super) fn create(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    pipeline_cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_editor_overlay_pipeline"),
        layout: None,
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<Instance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &Instance::ATTRIBUTES,
            })],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: pipeline_cache,
    })
}
