use crate::gpu::RenderPassContext;

use super::{
    BloomInput, PostProcessPass,
    pipeline::{FullscreenPipeline, Layouts, PostProcessBindings},
};

pub(super) struct BloomPipelines {
    extract: FullscreenPipeline,
    classic: Option<[FullscreenPipeline; 2]>,
    mip_chain: Option<[FullscreenPipeline; 2]>,
}

impl BloomPipelines {
    pub(super) fn new(
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        layouts: &Layouts,
    ) -> Self {
        Self {
            extract: FullscreenPipeline::new(
                device,
                shader,
                &layouts.with_settings,
                PostProcessPass::FORMAT,
                "nara_bloom_extract",
                ["vs_main", "fs_extract"],
                None,
            ),
            classic: None,
            mip_chain: None,
        }
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        shader: &wgpu::ShaderModule,
        bindings: &mut PostProcessBindings,
        input: BloomInput<'_>,
        scene: [&wgpu::BindGroup; 2],
        radius: f32,
    ) -> wgpu::BindGroup {
        let device = context.device;
        let encoder = &mut *context.encoder;
        match input {
            BloomInput::Classic([first, second]) => {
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
                let first_group = bindings.texture(device, first.view);
                let second_group = bindings.texture(device, second.view);
                self.extract.draw_to(encoder, first.view, &scene);
                horizontal.draw_to(encoder, second.view, &[&first_group, scene[1]]);
                vertical.draw_to(encoder, first.view, &[&second_group, scene[1]]);
                first_group
            }
            BloomInput::MipChain(texture) => {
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
                self.extract.draw_to(encoder, &mips[0].view, &scene);
                // Mip zero already covers two scene pixels. Fade in coarser samples as the
                // radius reaches their scale, so animating the radius avoids discontinuities.
                let depth = (radius * 0.5).max(1.0).log2().min((mips.len() - 1) as f32);
                let steps = depth.ceil() as usize;
                for level in 0..steps {
                    downsample.draw_to(encoder, &mips[level + 1].view, &[&mips[level].group]);
                }
                for level in (0..steps).rev() {
                    let weight = f64::from(0.5 * (depth - level as f32).min(1.0));
                    let mut pass = upsample.begin(encoder, &mips[level].view, wgpu::LoadOp::Load);
                    pass.set_blend_constant(wgpu::Color {
                        r: weight,
                        g: weight,
                        b: weight,
                        a: weight,
                    });
                    upsample.draw(&mut pass, &[&mips[level + 1].group]);
                }
                mips[0].group.clone()
            }
        }
    }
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
