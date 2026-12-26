use crate::gpu::GpuAllocationId;
use std::collections::HashMap;

use crate::{Extent2d, ViewportRect, shader::builtin::SCENE_COLOR_MIPS};

use super::{
    GraphTexture, PooledTextureDescriptor, RenderPassContext, WgpuRenderError, begin_color_pass,
    post_process::pipeline::create_fullscreen_pipeline,
};

/// Builds a linear HDR mip chain for an individual view of a resolved scene-color attachment.
#[derive(Default)]
pub struct SceneColorMips {
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    chains: HashMap<wgpu::Texture, MipChain>,
}

struct MipChain {
    residency: GpuAllocationId,
    levels: Vec<(wgpu::TextureView, wgpu::BindGroup)>,
}

impl SceneColorMips {
    /// Releases bind groups and views whose pooled allocations have retired.
    pub fn prune(&mut self) {
        self.chains.retain(|_, chain| chain.residency.is_live());
    }

    #[must_use]
    pub fn descriptor(
        viewport: ViewportRect,
        format: wgpu::TextureFormat,
    ) -> PooledTextureDescriptor {
        let mut descriptor = PooledTextureDescriptor::target(
            Extent2d {
                width: viewport.physical_width,
                height: viewport.physical_height,
            },
            format,
        );
        descriptor.mip_level_count = descriptor.size.max_mips(descriptor.dimension);
        descriptor.usage |= wgpu::TextureUsages::COPY_DST;
        descriptor
    }

    /// Builds the chain from a resolved attachment and scratch declared by the caller's pass.
    pub fn record_from(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: GraphTexture<'_>,
        destination: GraphTexture<'_>,
        viewport: ViewportRect,
    ) -> Result<(), WgpuRenderError> {
        self.record_through(context, source, destination, viewport, u32::MAX)
    }

    /// Copies level zero and filters through the highest sampled level (inclusive).
    pub fn record_through(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: GraphTexture<'_>,
        destination: GraphTexture<'_>,
        viewport: ViewportRect,
        last_level: u32,
    ) -> Result<(), WgpuRenderError> {
        let source = source.texture.ok_or(WgpuRenderError::InvalidTarget(
            "scene color mip source needs a native texture",
        ))?;
        let texture = destination.texture.ok_or(WgpuRenderError::InvalidTarget(
            "scene color mip chain needs a native texture",
        ))?;
        let format = destination.target.format;
        context.encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d {
                    x: viewport.physical_x,
                    y: viewport.physical_y,
                    z: 0,
                },
                ..source.as_image_copy()
            },
            texture.as_image_copy(),
            texture.size(),
        );
        if texture.mip_level_count() == 1 || last_level == 0 {
            return Ok(());
        }
        let pipeline = self.pipelines.entry(format).or_insert_with(|| {
            let shader = context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("nara_scene_color_mips"),
                    source: wgpu::ShaderSource::Wgsl(SCENE_COLOR_MIPS.into()),
                });
            create_fullscreen_pipeline(
                context.device,
                "nara_scene_color_mips",
                None,
                (&shader, "vs_main"),
                (&shader, "fs_downsample"),
                format.into(),
                context.pipeline_cache(),
            )
        });
        let chain = self.chains.entry(texture.clone()).or_insert_with(|| {
            MipChain::new(
                context.device,
                texture,
                pipeline,
                destination
                    .allocation_id
                    .unwrap_or(GpuAllocationId::UNTRACKED),
            )
        });
        let levels = &chain.levels[..chain.levels.len().min(last_level as usize)];
        for (view, group) in levels {
            let mut pass = begin_color_pass(
                context.encoder,
                view,
                "nara_scene_color_mips",
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
        context.record_draw_calls(levels.len());
        Ok(())
    }
}

impl MipChain {
    fn new(
        device: &wgpu::Device,
        texture: &wgpu::Texture,
        pipeline: &wgpu::RenderPipeline,
        residency: GpuAllocationId,
    ) -> Self {
        let view = |level| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        let layout = pipeline.get_bind_group_layout(0);
        let mut previous = view(0);
        let levels = (1..texture.mip_level_count())
            .map(|level| {
                let next = view(level);
                let group = super::bind_group(
                    device,
                    "nara_scene_color_mips",
                    &layout,
                    &[super::texture_binding(0, &previous)],
                );
                previous = next.clone();
                (next, group)
            })
            .collect();
        Self { residency, levels }
    }
}
