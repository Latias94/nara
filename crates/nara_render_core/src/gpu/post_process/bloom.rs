use crate::{
    Extent2d,
    gpu::{
        GraphTexture, PooledTextureDescriptor, RasterPipeline, RenderPassContext, RenderTargetView,
        WgpuRenderError, begin_raster_pass, color_attachment,
        frame_graph::{FrameGraph, FrameNode},
    },
    graph::{PassId, PassIndex, ResourceId},
};

use super::{
    BloomMode, BloomSettings, BloomStep, PostProcessStep, SceneComposite, TargetSettings,
    pipeline::{BoundMip, FullscreenPipeline, PostProcessBindings},
};

const MAX_MIPS: u32 = 6;

pub(super) fn declare(
    graph: &mut FrameGraph,
    scene: ResourceId,
    extent: Extent2d,
    after: &[PassIndex],
    (bloom, compact): (BloomSettings, bool),
    view: Option<usize>,
    (velocity, bloom_mask): (Option<ResourceId>, Option<ResourceId>),
) -> ResourceId {
    let BloomSettings { mode, radius, .. } = bloom;
    let (label, descriptor) = match mode {
        BloomMode::Classic => ("bloom.a", classic_descriptor(bloom_extent(extent))),
        BloomMode::MipChain => {
            let mut desc = mip_descriptor(extent);
            // Radius animation only changes the dispatched levels. Only an explicit
            // budget downgrade can change the admitted backing descriptor.
            if compact {
                desc.mip_level_count = 1 + SceneComposite::bloom_mip_steps(extent, radius);
            }
            ("bloom.chain", desc)
        }
    };
    let extracted = graph.transient(label, descriptor);
    let mut reads = [scene, scene, scene];
    let mut read_count = 1;
    if let Some(velocity) = velocity {
        reads[read_count] = velocity;
        read_count += 1;
    }
    if let Some(bloom_mask) = bloom_mask {
        reads[read_count] = bloom_mask;
        read_count += 1;
    }
    graph.add_pass(
        PassId("nara.bloom.extract"),
        FrameNode::PostProcess {
            step: PostProcessStep::Bloom(BloomStep::Extract {
                mode,
                velocity: velocity.is_some(),
                bloom_mask: bloom_mask.is_some(),
            }),
            view,
        },
        &reads[..read_count],
        &[extracted],
        after,
    );
    match mode {
        BloomMode::Classic => {
            let horizontal = graph.transient("bloom.b", descriptor);
            add_pass(
                graph,
                "nara.bloom.horizontal",
                BloomStep::Horizontal,
                extracted,
                horizontal,
                view,
            );
            let vertical = graph.next_version(extracted);
            add_pass(
                graph,
                "nara.bloom.vertical",
                BloomStep::Vertical,
                horizontal,
                vertical,
                view,
            );
            vertical
        }
        BloomMode::MipChain => {
            let levels = 0..SceneComposite::bloom_mip_steps(extent, radius);
            let mut chain = extracted;
            for fine_mip in levels.clone() {
                let next = graph.next_version(chain);
                add_pass(
                    graph,
                    "nara.bloom.downsample",
                    BloomStep::Downsample { fine_mip },
                    chain,
                    next,
                    view,
                );
                chain = next;
            }
            for fine_mip in levels.rev() {
                let next = graph.next_version(chain);
                add_pass(
                    graph,
                    "nara.bloom.upsample",
                    BloomStep::Upsample { fine_mip },
                    chain,
                    next,
                    view,
                );
                chain = next;
            }
            chain
        }
    }
}

fn add_pass(
    graph: &mut FrameGraph,
    label: &'static str,
    step: BloomStep,
    source: ResourceId,
    output: ResourceId,
    view: Option<usize>,
) {
    graph.add_pass(
        PassId(label),
        FrameNode::PostProcess {
            step: PostProcessStep::Bloom(step),
            view,
        },
        &[source],
        &[output],
        &[],
    );
}

pub(in crate::gpu) fn bloom_extent(scene: Extent2d) -> Extent2d {
    Extent2d {
        width: scene.width.div_ceil(2),
        height: scene.height.div_ceil(2),
    }
}

fn classic_descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(extent, SceneComposite::FORMAT)
}

fn mip_descriptor(scene: Extent2d) -> PooledTextureDescriptor {
    let mut descriptor = classic_descriptor(bloom_extent(scene));
    descriptor.mip_level_count = descriptor.size.max_mips(descriptor.dimension).min(MAX_MIPS);
    descriptor
}

pub(super) fn mip_depth(extent: Extent2d, radius: f32) -> f32 {
    let last_level = mip_descriptor(extent).mip_level_count.saturating_sub(1);
    (radius * 0.5).max(1.0).log2().min(last_level as f32)
}

fn upsample_weight(depth: f32, fine_mip: u32) -> f64 {
    f64::from(0.5 * (depth - fine_mip as f32).min(1.0))
}

const HISTORY: &str = "nara.bloom.extract";

pub(in crate::gpu) fn history_texture(extent: Extent2d) -> (&'static str, PooledTextureDescriptor) {
    (HISTORY, classic_descriptor(bloom_extent(extent)))
}

#[derive(Default)]
pub(super) struct BloomPipelines {
    extract: [Option<FullscreenPipeline>; 2],
    extract_masked: [Option<FullscreenPipeline>; 2],
    temporal: Option<wgpu::RenderPipeline>,
    classic: Option<[FullscreenPipeline; 2]>,
    mip_chain: Option<[FullscreenPipeline; 2]>,
}

impl BloomPipelines {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        shader: &wgpu::ShaderModule,
        bindings: &mut PostProcessBindings,
        step: BloomStep,
        source: GraphTexture<'_>,
        output: GraphTexture<'_>,
        (velocity, bloom_mask): (Option<GraphTexture<'_>>, Option<GraphTexture<'_>>),
        settings: &TargetSettings,
    ) -> Result<(), WgpuRenderError> {
        context.insert_debug_marker(match step {
            BloomStep::Extract { .. } => "post.bloom.extract",
            BloomStep::Horizontal => "post.bloom.horizontal",
            BloomStep::Vertical => "post.bloom.vertical",
            BloomStep::Downsample { .. } => "post.bloom.downsample",
            BloomStep::Upsample { .. } => "post.bloom.upsample",
        });
        let device = context.device;
        match step {
            BloomStep::Extract { mode, .. } => {
                let extent = context
                    .active_viewport()
                    .map_or(source.target.extent, |viewport| viewport.extent());
                let source_group = bindings.texture(context, source.target.view);
                let view = match mode {
                    BloomMode::Classic => {
                        validate_classic_bloom(source.target, output.target, bloom_extent(extent))?;
                        output.target.view.clone()
                    }
                    BloomMode::MipChain => {
                        let texture = mip_texture(output)?;
                        let mut desc = mip_descriptor(extent);
                        if settings.mip_depth == 0. && texture.mip_level_count() == 1 {
                            desc.mip_level_count = 1;
                        }
                        if !matches_bloom_texture(texture, desc) {
                            return Err(WgpuRenderError::InvalidTarget(
                                "invalid bloom mip texture",
                            ));
                        }
                        bound_mip(bindings.mips(context, texture), 0)?.view.clone()
                    }
                };
                if let Some(id) = context.active_view_id()
                    && let Some(metadata) = context.view_frame_context_3d(id).copied()
                {
                    let (_, descriptor) = history_texture(extent);
                    let reset = metadata.temporal.reset_lighting
                        || context.scene_color_sampling_changed(id);
                    let [history] =
                        context.prepare_history_group(id, [(HISTORY, descriptor, reset)])?;
                    let current = history.current.clone();
                    let previous = history.prev.cloned();
                    let mut values = settings.values;
                    values.bloom_history = u32::from(history.history_valid);
                    values.bloom_velocity = u32::from(velocity.is_some());
                    values.has_bloom_mask = u32::from(bloom_mask.is_some());
                    let active = context
                        .view_plan(id)
                        .map_or(metadata.viewport, |plan| plan.resolution.render_rect);
                    if let Some(texture) = velocity.or(bloom_mask) {
                        values.motion_region =
                            crate::gpu::RegionUniform::try_from(crate::ImageRegion {
                                active,
                                allocation: texture.target.extent,
                            })
                            .map_err(|_| {
                                WgpuRenderError::InvalidTarget("invalid bloom motion region")
                            })?;
                    }
                    if context.scene_color_dejittered() {
                        values.velocity_offset = context
                            .view_plan(id)
                            .filter(|p| p.sampling.current.phase_count > 1)
                            .map_or(metadata.jitter_pixels, |p| p.sampling.current.jitter_pixels)
                            .to_array();
                    } else {
                        values.jitter_delta =
                            (metadata.previous_jitter_pixels - metadata.jitter_pixels).to_array();
                    }
                    let buffer = context.upload_buffer(
                        "nara_bloom_temporal",
                        wgpu::BufferUsages::UNIFORM,
                        bytemuck::bytes_of(&values),
                    )?;
                    let uniform = bindings.uniform(context, &buffer);
                    let previous =
                        bindings.texture(context, previous.as_ref().unwrap_or(source.target.view));
                    let aux = bindings.bloom_aux(
                        context,
                        velocity.map_or(source.target.view, |velocity| velocity.target.view),
                        bloom_mask.map_or(source.target.view, |mask| mask.target.view),
                    );
                    let pipeline = self.temporal.get_or_insert_with(|| {
                        RasterPipeline {
                            vertex: (shader, "vs_main"),
                            layout: Some(&bindings.layouts.bloom_extract),
                            cache: context.pipeline_cache(),
                            ..RasterPipeline::fullscreen(
                                "nara_bloom_temporal",
                                shader,
                                "fs_extract_temporal",
                                &[
                                    Some(SceneComposite::FORMAT.into()),
                                    Some(SceneComposite::FORMAT.into()),
                                ],
                            )
                        }
                        .create(device)
                    });
                    let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
                    let mut pass = begin_raster_pass(
                        context,
                        "nara_bloom_temporal",
                        &[
                            color_attachment(&view, clear, None),
                            color_attachment(&current, clear, None),
                        ],
                        None,
                    );
                    pass.set_pipeline(pipeline);
                    for (index, group) in [&source_group, &uniform, &previous, &aux]
                        .into_iter()
                        .enumerate()
                    {
                        pass.set_bind_group(index as u32, group, &[]);
                    }
                    pass.draw(0..3, 0..1);
                    drop(pass);
                    context.mark_history_written(id, HISTORY);
                } else {
                    let karis = mode == BloomMode::MipChain;
                    if let Some(mask) = bloom_mask {
                        let pipeline =
                            self.extract_masked[usize::from(karis)].get_or_insert_with(|| {
                                FullscreenPipeline::new(
                                    device,
                                    shader,
                                    &bindings.layouts.bloom_extract,
                                    SceneComposite::FORMAT,
                                    "nara_bloom_extract_masked",
                                    [
                                        "vs_main",
                                        if karis {
                                            "fs_extract_karis_masked"
                                        } else {
                                            "fs_extract_masked"
                                        },
                                    ],
                                    None,
                                    context.pipeline_cache(),
                                )
                            });
                        let aux = bindings.bloom_aux(context, source.target.view, mask.target.view);
                        let mut values = settings.values;
                        values.has_bloom_mask = 1;
                        let active = context
                            .active_viewport()
                            .filter(|vp| {
                                vp.physical_x.saturating_add(vp.physical_width)
                                    <= mask.target.extent.width
                                    && vp.physical_y.saturating_add(vp.physical_height)
                                        <= mask.target.extent.height
                            })
                            .or_else(|| crate::ViewportRect::from_extent(mask.target.extent))
                            .ok_or(WgpuRenderError::InvalidTarget("invalid bloom mask region"))?;
                        values.motion_region =
                            crate::gpu::RegionUniform::try_from(crate::ImageRegion {
                                active,
                                allocation: mask.target.extent,
                            })
                            .map_err(|_| {
                                WgpuRenderError::InvalidTarget("invalid bloom mask region")
                            })?;
                        let buffer = context.upload_buffer(
                            "nara_bloom_extract_mask",
                            wgpu::BufferUsages::UNIFORM,
                            bytemuck::bytes_of(&values),
                        )?;
                        let uniform = bindings.uniform(context, &buffer);
                        pipeline.draw_to(
                            context,
                            &view,
                            &[&source_group, &uniform, &source_group, &aux],
                        );
                    } else {
                        let pipeline = self.extract[usize::from(karis)].get_or_insert_with(|| {
                            FullscreenPipeline::new(
                                device,
                                shader,
                                &bindings.layouts.with_settings,
                                SceneComposite::FORMAT,
                                "nara_bloom_extract",
                                [
                                    "vs_main",
                                    if karis {
                                        "fs_extract_karis"
                                    } else {
                                        "fs_extract"
                                    },
                                ],
                                None,
                                context.pipeline_cache(),
                            )
                        });
                        pipeline.draw_to(context, &view, &[&source_group, &settings.uniform]);
                    }
                }
            }
            BloomStep::Horizontal | BloomStep::Vertical => {
                validate_classic_bloom(source.target, output.target, source.target.extent)?;
                let [horizontal, vertical] = self.classic.get_or_insert_with(|| {
                    let cache = context.pipeline_cache();
                    let pipeline = |label, fragment| {
                        FullscreenPipeline::new(
                            device,
                            shader,
                            &bindings.layouts.with_settings,
                            SceneComposite::FORMAT,
                            label,
                            ["vs_main", fragment],
                            None,
                            cache,
                        )
                    };
                    [
                        pipeline("nara_bloom_horizontal", "fs_horizontal"),
                        pipeline("nara_bloom_vertical", "fs_vertical"),
                    ]
                });
                let pipeline = if step == BloomStep::Horizontal {
                    horizontal
                } else {
                    vertical
                };
                let group = bindings.texture(context, source.target.view);
                pipeline.draw_to(context, output.target.view, &[&group, &settings.uniform]);
            }
            BloomStep::Downsample { fine_mip } | BloomStep::Upsample { fine_mip } => {
                let texture = mip_texture(output)?;
                if source.texture != Some(texture) {
                    return Err(WgpuRenderError::InvalidTarget(
                        "bloom mip versions must share one texture",
                    ));
                }
                let [downsample, upsample] = self.mip_chain.get_or_insert_with(|| {
                    let cache = context.pipeline_cache();
                    let pipeline = |label, fragment, blend| {
                        FullscreenPipeline::new(
                            device,
                            shader,
                            &bindings.layouts.sample,
                            SceneComposite::FORMAT,
                            label,
                            ["vs_bloom_mip", fragment],
                            blend,
                            cache,
                        )
                    };
                    [
                        pipeline("nara_bloom_downsample", "fs_bloom_downsample", None),
                        pipeline(
                            "nara_bloom_upsample",
                            "fs_bloom_upsample",
                            Some(UPSAMPLE_BLEND),
                        ),
                    ]
                });
                let mips = bindings.mips(context, texture);
                let fine = bound_mip(mips, fine_mip)?;
                let coarse = bound_mip(mips, fine_mip + 1)?;
                if matches!(step, BloomStep::Upsample { .. }) {
                    let weight = upsample_weight(settings.mip_depth, fine_mip);
                    let mut pass = upsample.begin(context, &fine.view, wgpu::LoadOp::Load);
                    pass.set_blend_constant(wgpu::Color {
                        r: weight,
                        g: weight,
                        b: weight,
                        a: weight,
                    });
                    upsample.draw(&mut pass, &[&coarse.group]);
                } else {
                    downsample.draw_to(context, &coarse.view, &[&fine.group]);
                }
            }
        }
        context.record_draw_calls(1);
        Ok(())
    }
}

pub(super) fn result_view(
    context: &mut RenderPassContext<'_>,
    bindings: &mut PostProcessBindings,
    result: GraphTexture<'_>,
    mode: BloomMode,
) -> Result<wgpu::TextureView, WgpuRenderError> {
    match mode {
        BloomMode::Classic => Ok(result.target.view.clone()),
        BloomMode::MipChain => {
            let mips = bindings.mips(context, mip_texture(result)?);
            Ok(bound_mip(mips, 0)?.view.clone())
        }
    }
}

pub(super) fn bind_result(
    context: &mut RenderPassContext<'_>,
    bindings: &mut PostProcessBindings,
    result: GraphTexture<'_>,
    mode: BloomMode,
) -> Result<wgpu::BindGroup, WgpuRenderError> {
    match mode {
        BloomMode::Classic => Ok(bindings.texture(context, result.target.view)),
        BloomMode::MipChain => {
            let mips = bindings.mips(context, mip_texture(result)?);
            Ok(bound_mip(mips, 0)?.group.clone())
        }
    }
}

fn mip_texture(binding: GraphTexture<'_>) -> Result<&wgpu::Texture, WgpuRenderError> {
    binding
        .texture
        .ok_or(WgpuRenderError::InvalidTarget("missing bloom mip texture"))
}

fn bound_mip(mips: &[BoundMip], level: u32) -> Result<&BoundMip, WgpuRenderError> {
    mips.get(level as usize)
        .ok_or(WgpuRenderError::InvalidTarget("invalid bloom mip level"))
}

pub(super) fn validate_classic_bloom(
    source: RenderTargetView<'_>,
    output: RenderTargetView<'_>,
    extent: Extent2d,
) -> Result<(), WgpuRenderError> {
    let texture = output.view.texture();
    let descriptor = classic_descriptor(extent);
    if output.extent != extent
        || output.format != descriptor.format
        || !matches_bloom_texture(texture, descriptor)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid classic bloom attachment",
        ));
    }
    if source.view.texture() == texture {
        return Err(WgpuRenderError::InvalidTarget(
            "classic bloom attachments must use distinct textures",
        ));
    }
    Ok(())
}

fn matches_bloom_texture(texture: &wgpu::Texture, descriptor: PooledTextureDescriptor) -> bool {
    let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    texture.size() == descriptor.size
        && texture.format() == descriptor.format
        && texture.dimension() == descriptor.dimension
        && texture.sample_count() == descriptor.sample_count
        && texture.mip_level_count() == descriptor.mip_level_count
        && texture.usage().contains(usage)
}

// A normalized mix retains constant-field brightness and keeps each mip within the f16 range.
const UPSAMPLE_BLEND: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Constant,
        dst_factor: wgpu::BlendFactor::OneMinusConstant,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent::REPLACE,
};

#[cfg(test)]
#[path = "../../../tests/unit/gpu/post_process/bloom.rs"]
mod tests;
