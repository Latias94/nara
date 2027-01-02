use crate::{Color, Extent2d, ViewportRect, shader::builtin::MSAA_DEPTH};

use super::{
    PooledTextureDescriptor, RasterPipeline, RenderPassContext, RenderPipelineCache,
    RenderTargetView, WgpuRenderError, begin_color_pass, begin_depth_pass_with_load, bind_group,
    binding, depth_state, premultiplied_clear_color, set_viewport, texture_binding,
};

pub const fn multisampled_color_descriptor(
    extent: Extent2d,
    format: wgpu::TextureFormat,
    samples: u32,
) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        sample_count: samples,
        ..PooledTextureDescriptor::target(extent, format)
    }
}

pub struct MsaaPipelines {
    shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    color: RenderPipelineCache<(wgpu::TextureFormat, u32)>,
    clear_color: RenderPipelineCache<(wgpu::TextureFormat, u32, bool)>,
    clear_groups: super::ResidencyBindGroupCache<(wgpu::RenderPipeline, wgpu::Buffer)>,
    color_sources: super::ResidencyBindGroupCache<(wgpu::RenderPipeline, wgpu::TextureView)>,
    depth_sources: super::ResidencyBindGroupCache<wgpu::TextureView>,
    mask_sources: super::ResidencyBindGroupCache<wgpu::TextureView>,
    resolve_depth: Option<wgpu::RenderPipeline>,
    resolve_min_mask: Option<wgpu::RenderPipeline>,
    clear_depth: Option<wgpu::RenderPipeline>,
    clear_outline: Option<wgpu::RenderPipeline>,
}

impl MsaaPipelines {
    pub fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        Self {
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_3d_msaa"),
                source: wgpu::ShaderSource::Wgsl(MSAA_DEPTH.into()),
            }),
            pipeline_cache: cache.cloned(),
            color: RenderPipelineCache::new(device, 4),
            clear_color: RenderPipelineCache::new(device, 8),
            clear_groups: Default::default(),
            color_sources: Default::default(),
            depth_sources: Default::default(),
            mask_sources: Default::default(),
            resolve_depth: None,
            resolve_min_mask: None,
            clear_depth: None,
            clear_outline: None,
        }
    }

    /// Advance residency once per submission, including frames without an MSAA view.
    pub fn begin_frame(&mut self) {
        self.clear_groups.begin_frame();
        self.color_sources.begin_frame();
        self.depth_sources.begin_frame();
        self.mask_sources.begin_frame();
    }

    /// None copies a color source. Some selects a viewport clear, with or without depth.
    pub fn prewarm_color(
        &mut self,
        format: wgpu::TextureFormat,
        samples: u32,
        clear: Option<bool>,
        frame: u64,
    ) -> Result<bool, WgpuRenderError> {
        self.color_pipeline(format, samples, clear, frame, None)
            .map(|(_, hit)| hit)
    }

    fn color_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        samples: u32,
        clear: Option<bool>,
        frame: u64,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Result<(wgpu::RenderPipeline, bool), WgpuRenderError> {
        let cache = self.pipeline_cache.as_ref().or(cache);
        let mut created = false;
        let create = |device: &wgpu::Device| {
            created = true;
            let entry = if clear.is_some() {
                ("nara_3d_viewport_clear_color", "fs_clear_color")
            } else {
                ("nara_3d_msaa", "fs_color")
            };
            Ok((
                create_pipeline(
                    device,
                    &self.shader,
                    entry,
                    Some(format),
                    samples,
                    clear.filter(|v| *v).map(|_| false),
                    cache,
                ),
                (),
            ))
        };
        let (pipeline, ()) = match clear {
            Some(depth) => {
                self.clear_color
                    .get_or_try_create((format, samples, depth), frame, create)?
            }
            None => self
                .color
                .get_or_try_create((format, samples), frame, create)?,
        };
        Ok((pipeline, !created))
    }

    pub fn prepare_clear_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        format: wgpu::TextureFormat,
        samples: u32,
        with_depth: bool,
        color: Color,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroup), WgpuRenderError> {
        let (pipeline, _) = self.color_pipeline(
            format,
            samples,
            Some(with_depth),
            frame,
            context.pipeline_cache(),
        )?;
        let linear = premultiplied_clear_color(color);
        let rgba = [
            linear.r as f32,
            linear.g as f32,
            linear.b as f32,
            linear.a as f32,
        ];
        let (uniform, allocation) = context.upload_buffer_with_allocation(
            "nara_3d_viewport_clear_color",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rgba),
        )?;
        let group =
            self.clear_groups
                .get((pipeline.clone(), uniform.clone()), &[allocation], || {
                    bind_group(
                        context.device,
                        "nara_3d_viewport_clear_color",
                        &pipeline.get_bind_group_layout(0),
                        &[binding(2, uniform.as_entire_binding())],
                    )
                });
        Ok((pipeline, group))
    }

    pub fn clear_viewport_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        target: RenderTargetView<'_>,
        viewport: ViewportRect,
        color: Color,
        preserve_outside: bool,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let (pipeline, binding) =
            self.prepare_clear_color(context, target.format, 1, false, color, frame)?;
        let load = if preserve_outside {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };
        let mut pass = begin_color_pass(context, target.view, "nara_3d_clear_viewport", load);
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    pub fn copy_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: RenderTargetView<'_>,
        color: RenderTargetView<'_>,
        samples: u32,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        self.copy_color_with_allocation(context, (source, None), color, samples, frame)
    }

    pub fn copy_color_with_allocation(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: (RenderTargetView<'_>, Option<super::GpuAllocationId>),
        color: RenderTargetView<'_>,
        samples: u32,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        self.copy_color_region(context, source, color, samples, frame, None)
    }

    /// Restrict a copy to the admitted viewport and load a previously published destination.
    pub fn copy_color_region(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (source, allocation): (RenderTargetView<'_>, Option<super::GpuAllocationId>),
        color: RenderTargetView<'_>,
        samples: u32,
        frame: u64,
        region: Option<(ViewportRect, bool)>,
    ) -> Result<(), WgpuRenderError> {
        let (pipeline, _) =
            self.color_pipeline(color.format, samples, None, frame, context.pipeline_cache())?;
        let binding = self.color_sources.optional(
            (pipeline.clone(), source.view.clone()),
            [allocation],
            || source_binding(context.device, &pipeline, 0, source.view),
        );
        let label = if samples == 4 {
            "nara_3d_msaa_seed"
        } else {
            "nara_3d_scene_color_copy"
        };
        let load = if matches!(region, Some((_, true))) {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };
        let mut pass = begin_color_pass(context, color.view, label, load);
        if let Some((rect, _)) = region {
            set_viewport(&mut pass, rect);
        }
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    pub fn prewarm_depth(&mut self, device: &wgpu::Device) -> bool {
        let hit = self.resolve_depth.is_some();
        let cache = self.pipeline_cache.as_ref();
        self.resolve_depth.get_or_insert_with(|| {
            create_pipeline(
                device,
                &self.shader,
                ("nara_3d_msaa", "fs_depth"),
                None,
                1,
                Some(true),
                cache,
            )
        });
        hit
    }
    pub fn resolve_depth(
        &mut self,
        context: &mut RenderPassContext<'_>,
        depth: super::GraphTexture<'_>,
        target: RenderTargetView<'_>,
        preserve: bool,
        viewport: ViewportRect,
    ) {
        self.prewarm_depth(context.device);
        let pipeline = self.resolve_depth.as_ref().unwrap();
        let binding =
            self.depth_sources
                .optional(depth.target.view.clone(), [depth.allocation_id], || {
                    source_binding(context.device, pipeline, 1, depth.target.view)
                });
        let load = if preserve {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(0.0)
        };
        let mut pass =
            begin_depth_pass_with_load(context, "nara_3d_msaa_resolve_depth", target.view, load);
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }

    /// Conservatively resolves a multisampled `R8Unorm` mask by taking the minimum across samples.
    /// This prevents bright bloom-exempt silhouettes from leaking fractional background mask values.
    pub fn resolve_min_mask(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: super::GraphTexture<'_>,
        target: RenderTargetView<'_>,
        preserve: bool,
        viewport: ViewportRect,
    ) {
        let cache = self.pipeline_cache.as_ref().or(context.pipeline_cache());
        let pipeline = self.resolve_min_mask.get_or_insert_with(|| {
            create_pipeline(
                context.device,
                &self.shader,
                ("nara_3d_msaa_resolve_min_mask", "fs_resolve_min_mask"),
                Some(wgpu::TextureFormat::R8Unorm),
                1,
                None,
                cache,
            )
        });
        let binding =
            self.mask_sources
                .optional(source.target.view.clone(), [source.allocation_id], || {
                    source_binding(context.device, pipeline, 3, source.target.view)
                });
        let load = if preserve {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::WHITE)
        };
        let mut pass =
            begin_color_pass(context, target.view, "nara_3d_msaa_resolve_min_mask", load);
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }

    pub fn prewarm_depth_clear(&mut self, device: &wgpu::Device) -> bool {
        let hit = self.clear_depth.is_some();
        self.depth_clear(device);
        hit
    }

    pub fn depth_clear(&mut self, device: &wgpu::Device) -> &wgpu::RenderPipeline {
        let cache = self.pipeline_cache.as_ref();
        self.clear_depth.get_or_insert_with(|| {
            create_pipeline(
                device,
                &self.shader,
                ("nara_3d_msaa", "fs_clear_depth"),
                None,
                1,
                Some(true),
                cache,
            )
        })
    }

    pub fn prewarm_outline_clear(&mut self, device: &wgpu::Device) -> bool {
        let hit = self.clear_outline.is_some();
        self.outline_clear_pipeline(device, None);
        hit
    }

    fn outline_clear_pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> &wgpu::RenderPipeline {
        let cache = self.pipeline_cache.as_ref().or(cache);
        self.clear_outline.get_or_insert_with(|| {
            create_pipeline(
                device,
                &self.shader,
                ("nara_3d_msaa", "fs_clear_outline"),
                Some(wgpu::TextureFormat::Rgba8Unorm),
                1,
                None,
                cache,
            )
        })
    }

    /// Removes the previous view's coverage only where the current opaque backdrop replaces it.
    pub fn clear_outline(
        &mut self,
        context: &mut RenderPassContext<'_>,
        target: RenderTargetView<'_>,
        viewport: ViewportRect,
    ) {
        let pipeline = self.outline_clear_pipeline(context.device, context.pipeline_cache());
        let mut pass = begin_color_pass(
            context,
            target.view,
            "nara_3d_outline_clear",
            wgpu::LoadOp::Load,
        );
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }
}

fn source_binding(
    device: &wgpu::Device,
    pipeline: &wgpu::RenderPipeline,
    binding: u32,
    view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    bind_group(
        device,
        "nara_3d_msaa_source",
        &pipeline.get_bind_group_layout(0),
        &[texture_binding(binding, view)],
    )
}

fn create_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    (label, fragment): (&str, &str),
    color: Option<wgpu::TextureFormat>,
    samples: u32,
    depth_write: Option<bool>,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let targets = color.map(|format| Some(format.into()));
    RasterPipeline {
        depth: depth_write.map(|write| {
            depth_state(
                wgpu::TextureFormat::Depth32Float,
                write,
                wgpu::CompareFunction::Always,
            )
        }),
        samples,
        cache,
        ..RasterPipeline::fullscreen(label, shader, fragment, targets.as_slice())
    }
    .create(device)
}
