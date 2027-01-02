use super::*;
use nara_render_core::{
    Extent2d,
    gpu::{
        ColorGradingLut, FrameReadback, GpuContext, RasterPipeline, begin_raster_pass, bind_group,
        binding, color_attachment,
    },
};
use nara_render_core::{
    ImageRegion,
    gpu::{ColorGradingSettings, CompositeParameters as Op, GradingSnapshot, LutDomain},
};
use nara_render_settings::{
    ChromaticAberrationSettings, FilmGrainSettings, LensDistortionSettings, ScreenFadeSettings,
    ToneMapping, VignetteSettings,
};
use std::sync::Arc;
use wgpu::{
    BindingResource::{Sampler, TextureView as Tex},
    TextureFormat as F, TextureUsages as U,
    util::DeviceExt,
};

fn operation(parameters: Op) -> CompositeInvocation {
    CompositeInvocation {
        pass: PassId("test"),
        effect_index: 2,
        invocation_index: 3,
        parameters,
    }
}
fn view() -> ImageRegion {
    ImageRegion::full(Extent2d::new(8, 8).unwrap()).unwrap()
}
fn lut(flip: bool) -> [[u8; 4]; 8] {
    std::array::from_fn(|i| {
        [
            if (i & 1 != 0) ^ flip { 245 } else { 8 },
            if i & 2 != 0 { 255 } else { 16 },
            if i & 4 != 0 { 255 } else { 4 },
            255,
        ]
    })
}
fn grading(blend: f32) -> CompositeInvocation {
    let mut a = ColorGradingLut::try_new(2, lut(false)).unwrap();
    a.domain = LutDomain::Linear;
    let b = ColorGradingLut::try_new(2, lut(true)).unwrap();
    let images = [&a, &b].map(|lut| lut.image().inline_asset().map(|a| a.as_ref().clone()));
    operation(Op::ColorGrading(Arc::new(GradingSnapshot {
        images,
        settings: ColorGradingSettings {
            lut: Some(a),
            secondary_lut: Some(b),
            lut_blend: blend,
            contrast: 1.1,
            ..Default::default()
        },
    })))
}
#[test]
fn fusion_retains_both_domains_and_rejects_nonterminal_dither_and_reordering() {
    let grade = grading(0.);
    let dither = operation(Op::Dither {
        quantization_bits: 8,
    });
    let out = operation(Op::OutputTransfer {
        format: F::Rgba8UnormSrgb,
        encode_srgb: true,
    });
    assert!(FusedRun::compile(view(), &[dither.clone(), grade.clone()]).is_none());
    assert!(FusedRun::compile(view(), &[grade.clone(), grade.clone()]).is_none());
    assert!(FusedRun::compile(view(), std::slice::from_ref(&dither)).is_none());
    let run = FusedRun::compile(view(), &[grade, dither, out]).unwrap();
    assert!(run.grading.unwrap().images.iter().all(Option::is_some));
    assert_eq!(run.uniform.secondary[2..], [1., 2.]);
    assert_eq!(run.uniform.stages[0], 4 | 32);
}

#[test]
fn fusion_compiles_optics_pbr_neutral_lgg_and_film_grain_in_canonical_order() {
    let lens = operation(Op::LensDistortion(LensDistortionSettings {
        intensity: 0.4,
        scale: 1.25,
        ..Default::default()
    }));
    let ca = operation(Op::ChromaticAberration(ChromaticAberrationSettings {
        intensity: 0.6,
        start_offset: 0.2,
        ..Default::default()
    }));
    let tonemap = operation(Op::Tonemap {
        mapping: ToneMapping::PbrNeutral,
        exposure: None,
        bloom: None,
    });
    let grade = operation(Op::ColorGrading(Arc::new(GradingSnapshot {
        images: [None, None],
        settings: ColorGradingSettings {
            hue_shift: 90.0,
            lift: nara_core::Vec3::new(0.1, -0.1, 0.2),
            gamma: nara_core::Vec3::new(1.2, 1.0, 0.8),
            gain: nara_core::Vec3::new(1.5, 1.0, 0.5),
            ..Default::default()
        },
    })));
    let vignette = operation(Op::Vignette(VignetteSettings::default()));
    let grain = operation(Op::FilmGrain(FilmGrainSettings {
        intensity: 0.35,
        response: 0.6,
        grain_size: 2.0,
        animated: true,
        ..Default::default()
    }));
    let fade = operation(Op::Fade(ScreenFadeSettings {
        alpha: 0.25,
        ..Default::default()
    }));
    let out = operation(Op::OutputTransfer {
        format: F::Rgba8Unorm,
        encode_srgb: false,
    });

    assert!(FusedRun::compile(view(), &[ca.clone(), lens.clone()]).is_none());
    assert!(FusedRun::compile(view(), &[fade.clone(), grain.clone()]).is_none());
    assert!(FusedRun::compile(view(), &[grain.clone(), vignette.clone()]).is_none());

    let run = FusedRun::compile(
        view(),
        &[lens, ca, tonemap, grade, vignette, grain, fade, out],
    )
    .unwrap();
    assert!(run.grain_animated);
    assert_eq!(run.uniform.stages[0], 128 | 256 | 1 | 4 | 8 | 512 | 16 | 32);
    assert_eq!(run.uniform.stages[1], ToneMapping::PbrNeutral as u32);
    assert_eq!(run.uniform.lens, [0.4, 0.5, 0.5, 1.25]);
    assert_eq!(run.uniform.ca_grain, [0.6, 0.2, 0.35, 0.6]);
    assert_eq!(run.uniform.light[2], 2.0);
    assert_eq!(run.uniform.lift_hue[..3], [0.1, -0.1, 0.2]);
    assert!((run.uniform.lift_hue[3] - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
    assert_eq!(run.uniform.gamma[..3], [1.2, 1.0, 0.8]);
    assert_eq!(run.uniform.gain[..3], [1.5, 1.0, 0.5]);
}

const CUSTOM: &str = "
@group(0) @binding(0) var src:texture_2d<f32>;
@fragment fn fs_custom(@builtin(position) p:vec4f)->@location(0) vec4f {
    let c=textureLoad(src,vec2i(p.xy),0);
    return vec4f(c.bgr*vec3f(0.75,1.,0.875),c.a);
}
@fragment fn fs_overlay(@builtin(position) p:vec4f)->@location(0) vec4f {
    let c=textureLoad(src,vec2i(p.xy),0);
    return vec4f(0.125,0.0,0.0625,0.25)+0.75*c;
}";
fn image(gpu: &GpuContext, format: F, side: u32, cube: bool, data: &[u8]) -> wgpu::TextureView {
    image_with_mips(gpu, format, side, cube, data, 1)
}
fn image_with_mips(
    gpu: &GpuContext,
    format: F,
    side: u32,
    cube: bool,
    data: &[u8],
    levels: u32,
) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width: side,
        height: side,
        depth_or_array_layers: if cube { side } else { 1 },
    };
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: None,
        size,
        dimension: if cube {
            wgpu::TextureDimension::D3
        } else {
            wgpu::TextureDimension::D2
        },
        format,
        mip_level_count: levels,
        sample_count: 1,
        usage: U::COPY_DST
            | U::TEXTURE_BINDING
            | if cube {
                U::empty()
            } else {
                U::RENDER_ATTACHMENT | U::COPY_SRC
            },
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    if !data.is_empty() {
        gpu.queue().write_texture(
            texture.as_image_copy(),
            data,
            wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(side * format.block_copy_size(None).unwrap()),
                rows_per_image: Some(side),
                offset: 0,
            },
            size,
        );
    }
    texture.create_view(&wgpu::TextureViewDescriptor {
        mip_level_count: Some(1),
        ..Default::default()
    })
}
struct Oracle<'a> {
    gpu: &'a GpuContext,
    stock: wgpu::ShaderModule,
    effects: wgpu::ShaderModule,
    fused: wgpu::ShaderModule,
    custom: wgpu::ShaderModule,
}
impl Oracle<'_> {
    fn execute(&self, format: F, mode: u32, barrier: bool, fuse: bool) -> (Vec<u8>, usize) {
        let gpu = self.gpu;
        let device = gpu.device();
        let mut encoder = device.create_command_encoder(&Default::default());
        let pixels = std::array::from_fn::<_, 64, _>(|i| {
            if i % 8 == 0 {
                [0u16; 4]
            } else {
                [
                    if i % 3 == 0 { 0x4000 } else { 0x3000 },
                    0x3400,
                    0x3800,
                    0x3800,
                ]
            }
        });
        let mut source = image(gpu, F::Rgba16Float, 8, false, bytemuck::cast_slice(&pixels));
        let [a, b] = [false, true].map(|flip| {
            image(
                gpu,
                F::Rgba8Unorm,
                2,
                true,
                bytemuck::cast_slice(&lut(flip)),
            )
        });
        let glow = std::array::from_fn::<_, 16, _>(|i| {
            [
                if i % 3 == 0 { 0x3800u16 } else { 0x3000 },
                0x3400,
                if mode == 2 { 0x3600 } else { 0 },
                0,
            ]
        });
        let bloom = image_with_mips(
            gpu,
            F::Rgba16Float,
            4,
            false,
            bytemuck::cast_slice(&glow),
            if mode == 2 { 3 } else { 1 },
        );
        let exposure = image(
            gpu,
            F::Rgba32Float,
            1,
            false,
            bytemuck::cast_slice(&[1f32; 4]),
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            min_filter: wgpu::FilterMode::Linear,
            mag_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniform = |data: &[u8]| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                usage: wgpu::BufferUsages::UNIFORM,
                contents: data,
            })
        };
        let mut draws = 0;
        let mut draw = |entry: &str, target: F, run: CompositeUniform| {
            let output = image(gpu, target, 8, false, &[]);
            let mut settings = [0f32; 52];
            settings[..4].copy_from_slice(&[0., 0., 8., 8.]);
            settings[4..8].copy_from_slice(&[0., 0., 8., 8.]);
            settings[8..12].copy_from_slice(&run.fade);
            settings[13] = run.light[0];
            settings[15] = run.vignette[0];
            settings[16] = run.vignette[1];
            settings[17] = run.light[1];
            settings[18] = f32::from_bits(run.stages[1]);
            settings[19] = run.vignette[2];
            settings[21] = f32::from_bits(u32::from(run.stages[3] != 0));
            settings[40..44].copy_from_slice(&[0., 0.5, 0.5, 1.]);
            settings[44..48].copy_from_slice(&run.ca_grain);
            settings[48] = run.light[2];
            settings[49] = f32::from_bits(run.grain_meta[0]);
            let stock = uniform(bytemuck::cast_slice(&settings));
            let params = uniform(bytemuck::bytes_of(&run));
            let grading = uniform(bytemuck::cast_slice(&[
                run.primary,
                run.secondary,
                run.lift_hue,
                run.gamma,
                run.gain,
            ]));
            let bounds = uniform(bytemuck::cast_slice(&[0u32, 0, 8, 8]));
            let mut fxaa_data = [0f32; 20];
            fxaa_data[..3].copy_from_slice(&[0.1f32, 0.03, 8.]);
            let fxaa = uniform(bytemuck::cast_slice(&fxaa_data));
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &layout_entries(),
            });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let shader = match entry {
                "fs_fused" => &self.fused,
                "fs_fxaa" | "fs_color_grading" => &self.effects,
                "fs_custom" | "fs_overlay" => &self.custom,
                _ => &self.stock,
            };
            let pipeline = RasterPipeline {
                vertex: (&self.stock, "vs_main"),
                layout: (entry == "fs_fused").then_some(&pl),
                ..RasterPipeline::fullscreen(entry, shader, entry, &[Some(target.into())])
            }
            .create(device);
            let group = |i, entries: &[wgpu::BindGroupEntry<'_>]| {
                bind_group(
                    device,
                    "oracle",
                    &pipeline.get_bind_group_layout(i),
                    entries,
                )
            };
            let src = binding(0, Tex(&source));
            let filter = binding(1, Sampler(&sampler));
            let groups = match entry {
                "fs_fused" => vec![group(
                    0,
                    &[
                        src,
                        filter,
                        binding(2, params.as_entire_binding()),
                        binding(3, Tex(&a)),
                        binding(4, Tex(&b)),
                        binding(5, Tex(&bloom)),
                        binding(6, Tex(&exposure)),
                    ],
                )],
                "fs_color_grading" => vec![group(
                    0,
                    &[
                        src,
                        filter,
                        binding(2, grading.as_entire_binding()),
                        binding(3, Tex(&a)),
                        binding(4, Tex(&b)),
                    ],
                )],
                "fs_fxaa" => vec![group(
                    0,
                    &[
                        src,
                        binding(2, fxaa.as_entire_binding()),
                        binding(6, bounds.as_entire_binding()),
                    ],
                )],
                "fs_custom" | "fs_overlay" => vec![group(0, &[src])],
                "fs_bloom_hdr" | "fs_composite_bloom_world" => vec![
                    group(0, &[src, filter]),
                    group(1, &[binding(0, stock.as_entire_binding())]),
                    group(2, &[binding(0, Tex(&bloom))]),
                ],
                "fs_composite_world" => vec![
                    group(0, &[src, filter]),
                    group(1, &[binding(0, stock.as_entire_binding())]),
                ],
                _ => vec![
                    group(0, &[src]),
                    group(1, &[binding(0, stock.as_entire_binding())]),
                ],
            };
            let mut pass = begin_raster_pass(
                &mut encoder,
                entry,
                &[color_attachment(
                    &output,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    None,
                )],
                None,
            );
            pass.set_pipeline(&pipeline);
            for (i, g) in groups.iter().enumerate() {
                pass.set_bind_group(i as u32, g, &[]);
            }
            pass.draw(0..3, 0..1);
            drop(pass);
            draws += 1;
            source = output;
        };
        let hdr = F::Rgba16Float;
        let mut ops = vec![
            operation(Op::Tonemap {
                mapping: ToneMapping::Aces,
                bloom: None,
                exposure: None,
            }),
            grading(0.37),
            operation(Op::Vignette(VignetteSettings::default())),
            operation(Op::Fade(ScreenFadeSettings {
                alpha: 0.2,
                ..Default::default()
            })),
        ];
        if format != hdr {
            ops.push(operation(Op::Dither {
                quantization_bits: 8,
            }));
        }
        ops.push(operation(Op::OutputTransfer {
            format,
            encode_srgb: false,
        }));
        let run = |slice: &[CompositeInvocation]| FusedRun::compile(view(), slice).unwrap().uniform;
        let mut start = run(&ops[..2]);
        start.light[0] = 0.375;
        start.stages[2] = mode;
        start.glow = ImageRegion::full(Extent2d::new(4, 4).unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        if barrier {
            draw("fs_bloom_hdr", hdr, start);
            draw("fs_custom", hdr, start);
            start.stages[2] = 0;
        }
        if fuse && !barrier {
            let mut all = run(&ops);
            all.stages[2] = mode;
            all.light[0] = start.light[0];
            all.glow = start.glow;
            draw("fs_fused", format, all);
        } else {
            if fuse {
                draw("fs_fused", hdr, start);
            } else {
                draw(
                    if barrier {
                        "fs_composite_world"
                    } else {
                        "fs_composite_bloom_world"
                    },
                    hdr,
                    start,
                );
                draw("fs_color_grading", hdr, start);
            }
            if barrier {
                draw("fs_fxaa", hdr, start);
            }
            {
                draw(
                    if fuse { "fs_fused" } else { "fs_finish_camera" },
                    hdr,
                    run(&ops[2..4]),
                );
                if barrier {
                    draw("fs_overlay", hdr, start);
                }
                draw(
                    if fuse { "fs_fused" } else { "fs_output" },
                    format,
                    run(&ops[4..]),
                );
            }
        }
        gpu.queue().submit([encoder.finish()]);
        (
            FrameReadback::default()
                .read_texture(gpu, source.texture(), std::time::Duration::from_secs(10))
                .unwrap(),
            draws,
        )
    }
}
mod gpu_native {
    use super::*;
    #[test]
    #[ignore = "requires a native WebGPU adapter"]
    fn e16_fusion_matches_stock_draws_across_barriers() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        eprintln!("GPU adapter: {}", gpu.adapter().get_info().name);
        let shader = |src: &'static str| {
            gpu.device()
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: None,
                    source: wgpu::ShaderSource::Wgsl(src.into()),
                })
        };
        let oracle = Oracle {
            gpu: &gpu,
            stock: shader(nara_render_core::shader::builtin::POST_PROCESS),
            effects: shader(crate::shader::builtin::POST_EFFECTS),
            fused: shader(crate::shader::builtin::FUSED_COMPOSITE),
            custom: shader(CUSTOM),
        };
        for format in [F::Rgba16Float, F::Rgba8UnormSrgb] {
            for mode in [1, 2] {
                for barrier in [false, true] {
                    let (expected, full) = oracle.execute(format, mode, barrier, false);
                    let (actual, count) = oracle.execute(format, mode, barrier, true);
                    assert!(count < full);
                    if !barrier {
                        assert_eq!(count, 1);
                    }
                    assert!(actual.windows(2).any(|pair| pair[0] != pair[1]));
                    if format == F::Rgba16Float {
                        assert_eq!(expected, actual);
                    } else {
                        assert!(
                            expected
                                .iter()
                                .zip(&actual)
                                .all(|(a, b)| a.abs_diff(*b) <= 1)
                        );
                    }
                }
            }
        }
    }
}
