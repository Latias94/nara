use crate::{
    Extent2d,
    gpu::{
        GraphTexture, PooledTextureDescriptor, RenderPassContext, RenderTargetView,
        WgpuRenderError, frame_graph::FrameNode,
    },
    graph::{PassId, PassIndex, RenderGraph, ResourceId},
};

use super::{
    BloomMode, BloomStep, PostProcessPass, PostProcessStep, TargetSettings,
    pipeline::{BoundMip, FullscreenPipeline, PostProcessBindings},
};

const MAX_MIPS: u32 = 6;

pub(super) fn declare(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    scene: ResourceId,
    extent: Extent2d,
    after: &[PassIndex],
    mode: BloomMode,
    radius: f32,
) -> ResourceId {
    let (label, descriptor) = match mode {
        BloomMode::Classic => ("bloom.a", classic_descriptor(bloom_extent(extent))),
        BloomMode::MipChain => ("bloom.chain", mip_descriptor(extent)),
    };
    let extracted = graph.transient(label, descriptor);
    add_pass(
        graph,
        "nara.bloom.extract",
        BloomStep::Extract(mode),
        scene,
        extracted,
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
                &[],
            );
            let vertical = graph.next_version(extracted);
            add_pass(
                graph,
                "nara.bloom.vertical",
                BloomStep::Vertical,
                horizontal,
                vertical,
                &[],
            );
            vertical
        }
        BloomMode::MipChain => {
            let levels = 0..PostProcessPass::bloom_mip_steps(extent, radius);
            let mut chain = extracted;
            for fine_mip in levels.clone() {
                let next = graph.next_version(chain);
                add_pass(
                    graph,
                    "nara.bloom.downsample",
                    BloomStep::Downsample { fine_mip },
                    chain,
                    next,
                    &[],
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
                    &[],
                );
                chain = next;
            }
            chain
        }
    }
}

fn add_pass(
    graph: &mut RenderGraph<PooledTextureDescriptor, FrameNode>,
    label: &'static str,
    step: BloomStep,
    source: ResourceId,
    output: ResourceId,
    after: &[PassIndex],
) {
    graph.add_pass(
        PassId(label),
        FrameNode::PostProcess(PostProcessStep::Bloom(step)),
        &[source],
        &[output],
        after,
    );
}

pub(super) fn bloom_extent(scene: Extent2d) -> Extent2d {
    Extent2d {
        width: scene.width.div_ceil(2),
        height: scene.height.div_ceil(2),
    }
}

fn classic_descriptor(extent: Extent2d) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(extent, PostProcessPass::FORMAT)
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

#[derive(Default)]
pub(super) struct BloomPipelines {
    extract: Option<FullscreenPipeline>,
    classic: Option<[FullscreenPipeline; 2]>,
    mip_chain: Option<[FullscreenPipeline; 2]>,
}

impl BloomPipelines {
    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        shader: &wgpu::ShaderModule,
        bindings: &mut PostProcessBindings,
        step: BloomStep,
        [source, output]: [GraphTexture<'_>; 2],
        settings: &TargetSettings,
    ) -> Result<(), WgpuRenderError> {
        let device = context.device;
        let encoder = &mut *context.encoder;
        match step {
            BloomStep::Extract(mode) => {
                let pipeline = self.extract.get_or_insert_with(|| {
                    FullscreenPipeline::new(
                        device,
                        shader,
                        &bindings.layouts.with_settings,
                        PostProcessPass::FORMAT,
                        "nara_bloom_extract",
                        ["vs_main", "fs_extract"],
                        None,
                    )
                });
                let source_group = bindings.texture(device, source.target.view);
                let view = match mode {
                    BloomMode::Classic => {
                        validate_classic_bloom(
                            source.target,
                            output.target,
                            bloom_extent(source.target.extent),
                        )?;
                        output.target.view
                    }
                    BloomMode::MipChain => {
                        let texture = mip_texture(output)?;
                        if !matches_bloom_texture(texture, mip_descriptor(source.target.extent)) {
                            return Err(WgpuRenderError::InvalidTarget(
                                "invalid bloom mip texture",
                            ));
                        }
                        &bound_mip(bindings.mips(device, texture), 0)?.view
                    }
                };
                pipeline.draw_to(encoder, view, &[&source_group, &settings.uniform]);
            }
            BloomStep::Horizontal | BloomStep::Vertical => {
                validate_classic_bloom(source.target, output.target, source.target.extent)?;
                let [horizontal, vertical] = self.classic.get_or_insert_with(|| {
                    let pipeline = |label, fragment| {
                        FullscreenPipeline::new(
                            device,
                            shader,
                            &bindings.layouts.with_settings,
                            PostProcessPass::FORMAT,
                            label,
                            ["vs_main", fragment],
                            None,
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
                let group = bindings.texture(device, source.target.view);
                pipeline.draw_to(encoder, output.target.view, &[&group, &settings.uniform]);
            }
            BloomStep::Downsample { fine_mip } | BloomStep::Upsample { fine_mip } => {
                let texture = mip_texture(output)?;
                if source.texture != Some(texture) {
                    return Err(WgpuRenderError::InvalidTarget(
                        "bloom mip versions must share one texture",
                    ));
                }
                let [downsample, upsample] = self.mip_chain.get_or_insert_with(|| {
                    let pipeline = |label, fragment, blend| {
                        FullscreenPipeline::new(
                            device,
                            shader,
                            &bindings.layouts.sample,
                            PostProcessPass::FORMAT,
                            label,
                            ["vs_bloom_mip", fragment],
                            blend,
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
                let mips = bindings.mips(device, texture);
                let fine = bound_mip(mips, fine_mip)?;
                let coarse = bound_mip(mips, fine_mip + 1)?;
                if matches!(step, BloomStep::Upsample { .. }) {
                    let weight = upsample_weight(settings.mip_depth, fine_mip);
                    let mut pass = upsample.begin(encoder, &fine.view, wgpu::LoadOp::Load);
                    pass.set_blend_constant(wgpu::Color {
                        r: weight,
                        g: weight,
                        b: weight,
                        a: weight,
                    });
                    upsample.draw(&mut pass, &[&coarse.group]);
                } else {
                    downsample.draw_to(encoder, &coarse.view, &[&fine.group]);
                }
            }
        }
        context.record_draw_calls(1);
        Ok(())
    }
}

pub(super) fn bind_result(
    device: &wgpu::Device,
    bindings: &mut PostProcessBindings,
    result: GraphTexture<'_>,
    mode: BloomMode,
) -> Result<wgpu::BindGroup, WgpuRenderError> {
    match mode {
        BloomMode::Classic => Ok(bindings.texture(device, result.target.view)),
        BloomMode::MipChain => {
            let mips = bindings.mips(device, mip_texture(result)?);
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
mod tests {
    use super::*;

    #[test]
    fn fractional_radius_fades_in_the_next_mip() {
        let extent = Extent2d::new(17, 9).unwrap();
        let weight = |radius, fine_mip| upsample_weight(mip_depth(extent, radius), fine_mip);
        let just_wider = 4.01;

        assert_eq!(PostProcessPass::bloom_mip_steps(extent, 4.0), 1);
        assert_eq!(PostProcessPass::bloom_mip_steps(extent, just_wider), 2);
        assert_eq!(weight(4.0, 0), 0.5);
        assert_eq!(weight(just_wider, 0), 0.5);
        assert!((0.0..0.01).contains(&weight(just_wider, 1)));
        assert!(weight(just_wider, 1) > 0.0);
        assert!(weight(7.0, 1) > weight(6.0, 1));
        assert_eq!(PostProcessPass::bloom_mip_steps(extent, f32::INFINITY), 0);
    }
}
