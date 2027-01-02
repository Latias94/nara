//! Read back the actual fragment outputs, including both halves of an atlas.
use nara_post_process_3d::BuiltinReconstruction;
use nara_render_core::{gpu::*, *};
use std::time::Duration;
use wgpu::{TextureFormat as F, TextureUsages as U};

#[path = "../support/depth.rs"]
mod depth;

const ONE: u16 = 0x3c00;
const HALF: u16 = 0x3800;
#[derive(Clone, Copy)]
struct Case {
    mode: ReconstructionMode,
    width: u32,
    poison: u16,
    surfaces: bool,
    depth_poison: f32,
    translucent: bool,
    color: u16,
    previous_z: f32,
    predicted: u16,
    adaptation: f32,
    velocity: u16,
    reactive: u8,
    exposure: f32,
    jitter: f32,
    reset: bool,
    first: bool,
    class: u16,
}
pub(super) fn texture(gpu: &GpuContext, fmt: F, w: u32, h: u32, bytes: &[u8]) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width: w,
        height: h,
        depth_or_array_layers: 1,
    };
    let mut usage = U::TEXTURE_BINDING | U::RENDER_ATTACHMENT | U::COPY_SRC;
    if !bytes.is_empty() {
        usage |= U::COPY_DST;
    }
    let t = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("upscale oracle"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: fmt,
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    if !bytes.is_empty() {
        gpu.queue().write_texture(
            t.as_image_copy(),
            bytes,
            wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(bytes.len() as u32 / h),
                ..Default::default()
            },
            size,
        );
    }
    t.create_view(&Default::default())
}
pub(super) fn bound(v: &wgpu::TextureView, region: ImageRegion) -> ReconstructionTexture<'_> {
    ReconstructionTexture {
        allocation_id: None,
        target: RenderTargetView {
            view: v,
            format: v.texture().format(),
            extent: region.allocation,
        },
        region,
    }
}
fn render(
    gpu: &GpuContext,
    kernel: &mut BuiltinReconstruction,
    case: Case,
    split: bool,
) -> Vec<u16> {
    let device = gpu.device();
    let width = if split { 16 } else { 8 };
    let extent = Extent2d::new(width, 8).unwrap();
    let output = texture(gpu, F::Rgba16Float, width, 8, &[]);
    let z = texture(gpu, F::R16Float, width, 8, &[]);
    let stats = texture(gpu, F::Rgba8Unorm, width, 8, &[]);
    let depth = texture(gpu, F::Depth32Float, 12, 12, &[]);
    let mut encoder = device.create_command_encoder(&Default::default());
    if case.surfaces {
        depth::step(
            device,
            &mut encoder,
            &depth,
            ViewportRect::new(2, 2, case.width, case.width).unwrap(),
            case.depth_poison,
        );
    } else {
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.5),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        }));
    }
    let r = ImageRegion::new(
        ViewportRect::new(2, 2, case.width, case.width).unwrap(),
        Extent2d::new(12, 12).unwrap(),
    )
    .unwrap();
    let inside = |i: usize| {
        let axis = 2..2 + case.width as usize;
        axis.contains(&(i % 12)) && axis.contains(&(i / 12))
    };
    let src: Vec<_> = (0..144)
        .map(|i| {
            if case.translucent && inside(i) {
                // Black opaque, bright 1/64 coverage, then clear. The negative lobe
                // on the black texel cancels coverage but leaves positive red.
                return match i % 12 {
                    2 => [0, 0, 0, ONE],
                    3 => [0x4800, 0, 0, 0x2400],
                    _ => [0; 4],
                };
            }
            let v = if !inside(i) {
                case.poison
            } else if i % 2 == 0 {
                case.color
            } else {
                0x3000
            };
            [v, v, v, ONE]
        })
        .collect();
    let hdr = texture(gpu, F::Rgba16Float, 12, 12, bytemuck::cast_slice(&src));
    let motion = texture(
        gpu,
        F::Rgba16Float,
        12,
        12,
        bytemuck::cast_slice(&std::array::from_fn::<_, 144, _>(|i| {
            if case.surfaces && inside(i) && i % 12 >= 2 + case.width as usize / 2 {
                [ONE, 0, HALF, ONE]
            } else if inside(i) {
                [case.velocity, 0, case.predicted, case.class]
            } else {
                [case.poison; 4]
            }
        })),
    );
    let mask = texture(
        gpu,
        F::R8Unorm,
        12,
        12,
        &std::array::from_fn::<_, 144, _>(|i| {
            if inside(i) {
                case.reactive
            } else {
                case.poison as u8
            }
        }),
    );
    let exposure = texture(
        gpu,
        F::Rgba32Float,
        1,
        1,
        bytemuck::cast_slice(&[case.adaptation; 4]),
    );
    let previous = ImageRegion::new(ViewportRect::new(2, 2, 8, 8).unwrap(), r.allocation).unwrap();
    let prev: Vec<_> = (0..144)
        .map(|i| {
            let v = if (2..10).contains(&(i % 12)) && (2..10).contains(&(i / 12)) {
                HALF
            } else {
                case.poison
            };
            [v, v, v, ONE]
        })
        .collect();
    let history = texture(gpu, F::Rgba16Float, 12, 12, bytemuck::cast_slice(&prev));
    let old_z = texture(
        gpu,
        F::R32Float,
        12,
        12,
        bytemuck::cast_slice(&std::array::from_fn::<_, 144, _>(|i| {
            if (2..10).contains(&(i % 12)) && (2..10).contains(&(i / 12)) {
                case.previous_z
            } else {
                f32::from(case.poison)
            }
        })),
    );
    let prior_stats = texture(gpu, F::Rgba8Unorm, 12, 12, &[9, 0, 128, 255].repeat(144));
    let tier1 = case.mode == ReconstructionMode::BuiltinTier1;
    for x in (0..width).step_by(8) {
        let display = ImageRegion::new(ViewportRect::new(x, 0, 8, 8).unwrap(), extent).unwrap();
        let mut plan = ResolvedViewPlan::native(ViewResolution::new(display, r).unwrap());
        plan.reconstruction = case.mode;
        plan.reset.upscaler = case.reset;
        plan.sampling.current.jitter_pixels.x = if x == 0 { case.jitter } else { -case.jitter };
        plan.sampling.previous = Some(plan.sampling.current);
        let view = TemporalViewId {
            epoch: gpu.epoch(),
            source: RenderFrameSourceGeneration::try_acquire().unwrap(),
            target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
            registration_generation: 0,
            view_id: RenderViewId::try_acquire().unwrap(),
        };
        let color = bound(&output, display);
        let temporal = (case.mode != ReconstructionMode::Spatial).then_some(TemporalBinding {
            inputs: TemporalInputs {
                depth: bound(&depth, r),
                motion: bound(&motion, r),
                reactive: bound(&mask, r),
                exposure: TemporalExposure {
                    scene_pre_exposure: case.exposure,
                    previous_pre_exposure: 1.,
                    display_exposure: (!case.first).then_some(bound(
                        &exposure,
                        ImageRegion::full(Extent2d::new(1, 1).unwrap()).unwrap(),
                    )),
                },
            },
            history: ReconstructionHistoryBinding::Builtin {
                previous: (!case.first).then_some(ReconstructionHistory {
                    color: bound(&history, previous),
                    depth: bound(&old_z, previous),
                    statistics: tier1.then_some(bound(&prior_stats, previous)),
                }),
                candidate: ReconstructionHistory {
                    color,
                    depth: bound(&z, display),
                    statistics: tier1.then_some(bound(&stats, display)),
                },
            },
        });
        kernel
            .record(
                ReconstructionContext {
                    device,
                    encoder: &mut encoder,
                    native: None,
                },
                Reconstruct {
                    view,
                    plan,
                    color: bound(&hdr, r),
                    temporal,
                    output: color,
                },
            )
            .unwrap();
    }
    gpu.queue().submit([encoder.finish()]);
    let read = |view: &wgpu::TextureView| {
        FrameReadback::default()
            .read_texture(gpu, view.texture(), Duration::from_secs(10))
            .unwrap()
    };
    if case.mode != ReconstructionMode::Spatial {
        for (i, bytes) in read(&z).as_chunks::<2>().0.iter().enumerate() {
            let x = i % 8;
            let expected = if case.surfaces {
                // The first background column must borrow the foreground motion and depth.
                if x < 4 + 8 / case.width as usize {
                    0x3a00
                } else {
                    0x3400
                }
            } else {
                HALF
            };
            assert_eq!(u16::from_le_bytes(*bytes), expected, "D column {x}");
        }
        if tier1 && !case.translucent {
            let packed = read(&stats);
            if case.first && case.color == 0x3000 {
                // Constant 1/8 luminance. An unseeded pixel has no variance, confidence or lock.
                let expected = 1.125_f32.log2();
                for &[mean, sigma, trust, lock] in packed.as_chunks::<4>().0 {
                    assert!((f32::from(mean) * 16. / 255. - expected).abs() <= 8. / 255.);
                    assert_eq!((sigma, trust, lock), (0, 0, 0));
                }
            }
            assert!(packed.as_chunks::<4>().0.iter().all(|v| v[..2] != [0, 0]));
        }
    }
    read(&output)
        .as_chunks::<2>()
        .0
        .iter()
        .map(|v| u16::from_le_bytes([v[0], v[1]]))
        .collect()
}
mod gpu_native {
    use super::*;
    #[test]
    #[ignore = "requires a native WebGPU Core adapter"]
    fn e05_e09_e11_e21_reconstruct_pixels() {
        let gpu = GpuContext::request_with_requirements(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
            GpuDeviceRequirements {
                optional_features: wgpu::Features::empty(),
                allow_auto_optional_features: false,
                ..Default::default()
            },
        )
        .unwrap();
        eprintln!("GPU adapter: {}", gpu.adapter().get_info().name);
        assert!(
            !gpu.device()
                .features()
                .contains(wgpu::Features::FLOAT32_FILTERABLE)
        );
        use nara_core::{Mat4, Vec4};
        let mut kernel = BuiltinReconstruction::new(
            Default::default(),
            Mat4::from_cols(Vec4::X, Vec4::Y, -Vec4::W, Vec4::Z),
        );
        for mode in [
            ReconstructionMode::Spatial,
            ReconstructionMode::BuiltinTier0,
            ReconstructionMode::BuiltinTier1,
        ] {
            for width in [4, 8] {
                let case = Case {
                    mode,
                    width,
                    poison: 0,
                    surfaces: false,
                    depth_poison: 0.,
                    translucent: false,
                    color: ONE,
                    previous_z: 0.5,
                    predicted: ONE,
                    adaptation: 1.,
                    velocity: 0,
                    reactive: 0,
                    exposure: 1.,
                    jitter: 0.125,
                    reset: false,
                    first: false,
                    class: ONE,
                };
                let base = render(&gpu, &mut kernel, case, false);
                let split = render(&gpu, &mut kernel, case, true);
                let other = render(
                    &gpu,
                    &mut kernel,
                    Case {
                        jitter: -case.jitter,
                        ..case
                    },
                    false,
                );
                assert_ne!(base, other);
                for ((row, right), atlas) in base
                    .as_chunks::<32>()
                    .0
                    .iter()
                    .zip(other.as_chunks::<32>().0.iter())
                    .zip(split.as_chunks::<64>().0.iter())
                {
                    assert_eq!(row, &atlas[..32]);
                    assert_eq!(right, &atlas[32..]);
                }
                let mut run = |c| render(&gpu, &mut kernel, c, false);
                assert_eq!(
                    base,
                    run(Case {
                        poison: 0x7bff,
                        ..case
                    })
                );
                assert_ne!(
                    base,
                    run(Case {
                        color: HALF,
                        ..case
                    })
                );
                assert_ne!(
                    base,
                    run(Case {
                        jitter: -0.25,
                        ..case
                    })
                );
                let edge = run(Case {
                    translucent: true,
                    jitter: 0.25,
                    reset: true,
                    ..case
                });
                let pixels = edge.as_chunks::<4>().0;
                assert!(pixels.iter().any(|p| p[0] > ONE && p[3] > 0));
                assert!(
                    pixels
                        .iter()
                        .filter(|p| p[3] == 0)
                        .all(|p| p[..3] == [0; 3])
                );
                if width == 8 {
                    assert_eq!(pixels[1], [0; 4]);
                }
                if mode == ReconstructionMode::Spatial {
                    continue;
                }
                if mode == ReconstructionMode::BuiltinTier1 {
                    run(Case {
                        color: 0x3000,
                        first: true,
                        ..case
                    });
                }
                let blended = run(Case {
                    translucent: true,
                    jitter: 0.25,
                    ..case
                });
                assert!(blended.as_chunks::<4>().0.iter().any(|p| p[3] == 0));
                assert!(
                    blended
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| p[3] != 0 || p[..3] == [0; 3])
                );
                let step = Case {
                    surfaces: true,
                    jitter: 0.,
                    ..case
                };
                let winners = run(step);
                assert_eq!(
                    winners,
                    run(Case {
                        depth_poison: 1.,
                        ..step
                    })
                );
                let rejected = run(Case {
                    reset: true,
                    ..step
                });
                let end = 4 + 8 / width as usize;
                for (row, seed) in winners
                    .as_chunks::<32>()
                    .0
                    .iter()
                    .zip(rejected.as_chunks::<32>().0)
                {
                    assert_ne!(
                        row[16], seed[16],
                        "winning neighbor must contribute history"
                    );
                    assert_eq!(&row[4 * end..], &seed[4 * end..]);
                }
                let seed = run(Case {
                    reset: true,
                    ..case
                });
                let history_pixels = base.iter().zip(&seed).filter(|(a, b)| a != b).count();
                assert!(history_pixels > 0, "history must contribute");
                assert_eq!(
                    seed,
                    run(Case {
                        predicted: HALF,
                        ..case
                    })
                );
                assert_eq!(
                    seed,
                    run(Case {
                        adaptation: 0.,
                        ..case
                    })
                );
                assert_ne!(
                    base,
                    run(Case {
                        adaptation: 4.,
                        ..case
                    })
                );
                // Fractional reprojection makes all outer Catmull-Rom taps contribute.
                let subpixel = Case {
                    velocity: 0x2c00,
                    ..case
                };
                assert_eq!(
                    run(subpixel),
                    run(Case {
                        poison: 0x7bff,
                        ..subpixel
                    })
                );
                assert_eq!(
                    seed,
                    run(Case {
                        first: true,
                        ..case
                    })
                );
                assert_eq!(
                    seed,
                    run(Case {
                        exposure: f32::NAN,
                        ..case
                    })
                );
                assert_eq!(
                    seed,
                    run(Case {
                        velocity: 0x7c00,
                        ..case
                    })
                );
                assert_ne!(
                    base,
                    run(Case {
                        velocity: 0x3000,
                        ..case
                    })
                );
                assert_eq!(
                    seed,
                    run(Case {
                        previous_z: 0.125,
                        ..case
                    })
                );
                assert_eq!(
                    seed,
                    run(Case {
                        previous_z: 0.,
                        ..case
                    })
                );
                assert_eq!(
                    seed,
                    run(Case {
                        velocity: ONE,
                        ..case
                    })
                );
                assert_eq!(seed, run(Case { class: 0, ..case }));
                assert_eq!(
                    seed,
                    run(Case {
                        reactive: 255,
                        ..case
                    })
                );
                let brighter = run(Case {
                    exposure: 1.5,
                    ..case
                });
                assert!(brighter.iter().zip(&base).any(|(a, b)| a > b));
            }
        }
    }
}
