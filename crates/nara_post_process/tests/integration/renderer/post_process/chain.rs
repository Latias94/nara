use nara_post_process::{CustomPostProcess, PostProcessRegistryExt, SelectionOutline};
use nara_render_core::{
    PostProcessMode, RenderFrameBuilder, RenderFrameSourceGeneration, RenderTargetDependency,
    gpu::{
        ColorGradingLut, ColorGradingSettings, FxaaSettings, LutDomain, PostProcessPass,
        PostProcessStage, PostProcessViewScope,
    },
};

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn frozen_identity_lut_blends_linear_ramp_within_two_lsb() {
    use nara_render_core::{OverrideSnapshot, ViewOverrides};
    let extent = Extent2d::new(31, 2).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.linear_ramp"),
            TestPattern::new(
                r"
        @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
            let t = (floor(pixel.x) + 1.0) / 32.0;
            return vec4f(t, 0.5, 1.0 - t, 1.0);
        }",
            ),
        )
        .unwrap();
    let mut lut = ColorGradingLut::try_new(
        2,
        (0..8)
            .map(|i| {
                [
                    if i & 1 == 0 { 255 } else { 0 },
                    0,
                    if i & 4 == 0 { 255 } else { 0 },
                    255,
                ]
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();
    lut.domain = LutDomain::Linear;
    let mut views = ExtractedViews::default();
    let template = window_camera_packet(extent, None, Color::BLACK, camera);
    let window = Window::new("ramp", WindowResolution::new(extent.width, extent.height));
    let view = ExtractedView {
        target: RenderTarget::Window(window.id),
        ..template.views()[0]
    };
    views.push(view);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let unavailable = nara_asset::AssetProductRef::primary(
        "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
    );
    let missing = ColorGradingLut::try_from_image(2, unavailable).unwrap();
    let ramp = [0.25, 0., 0.125, 0.25, 0.375, 0.5, 0.625, 0.75, 1.];
    let cases = ramp
        .into_iter()
        .map(|w| (w, true, None))
        // Ordinary single and unavailable-secondary cases use the whole primary.
        .chain([(0.25, false, None), (0.25, false, Some(missing))]);
    for (index, (blend, identity, secondary_lut)) in cases.enumerate() {
        let generation = index as u64 + 1;
        let mut table = ViewOverrides::default();
        table.begin(generation);
        table.insert(
            view.id,
            ColorGradingSettings {
                lut: Some(lut.clone()),
                secondary_lut,
                lut_identity_mix: identity,
                lut_blend: blend,
                ..Default::default()
            },
        );
        let mut snapshot = OverrideSnapshot::new(generation);
        snapshot.capture(&table);
        views.set_overrides(snapshot);
        let mut builder = RenderFrameBuilder::new(source, generation, &views);
        builder.add_window(&window, false);
        let packet = builder.build().unwrap().packets()[0].clone();
        let input = linear_capture(&world, packet);
        let (pixels, report) = target.draw_with_world(&mut renderer, &world, &input);
        if index > 0 && identity {
            assert_no_native_creates(report.work);
        }
        let weight = if identity { blend } else { 1.0 };
        if index == 0 {
            write_readback_proof("linear-lut-quarter.png", extent, &[&pixels]);
        }
        for (x, pixel) in pixels.iter().enumerate() {
            let t = ((x % 31) + 1) as f32 / 32.;
            let expected = [
                t * (1. - weight) + (1. - t) * weight,
                0.5 * (1. - weight),
                (1. - t) * (1. - weight) + t * weight,
                1.,
            ]
            .map(|v| (255. * v).round() as u8);
            for (a, b) in pixel.iter().zip(expected) {
                assert!(
                    a.abs_diff(b) <= 2,
                    "x={x} weight={weight} {pixel:?} vs {expected:?}"
                );
            }
        }
    }
    assert!(world.get::<ColorGradingSettings>(camera).is_none());
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pixel_canvas_checkerboard_respects_physical_fit_and_independent_sampling() {
    use nara_render_core::PixelArtPreset2d;
    let mut renderer = gpu();
    println!("{:?}", renderer.context().adapter().get_info());
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.checker"),
            TestPattern::new(
                r"
        @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
            let v = f32((u32(pixel.x) + u32(pixel.y)) % 2u);
            return vec4f(v,1.0-v,0.0,1.0);
        }",
            ),
        )
        .unwrap();
    let mut world = World::new();
    let mut lut = ColorGradingLut::try_new(
        2,
        (0..8)
            .map(|i| {
                let bit = |b| if i & b == 0 { 0 } else { 255 };
                [bit(1), bit(4), bit(2), 255]
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();
    lut.domain = LutDomain::Linear;
    let camera = world
        .spawn((
            BloomSettings {
                enabled: true,
                threshold: 2.,
                ..Default::default()
            },
            ColorGradingSettings {
                lut: Some(lut),
                ..Default::default()
            },
            FxaaSettings::default(),
        ))
        .id();
    let cases = [
        (800, 600, 1., 80., 120., 2., true, true),
        (1000, 750, 1.25, 20., 105., 3., true, true),
        (1200, 900, 1.5, 120., 180., 3., true, true),
        (1600, 1200, 2., 0., 150., 5., true, true),
        (801, 601, 1., 81., 121., 2., true, true),
        (159, 90, 1., 0., 0.28125, 159. / 320., true, true),
        (800, 600, 1., 0., 75., 2.5, false, true),
        (800, 600, 1., 80., 120., 2., true, false),
        (604, 600, 1.25, 0., 130.125, 604. / 320., false, true),
        (624, 600, 1.25, 0., 124.5, 624. / 320., false, true),
    ];
    for (index, (width, height, dpi, x0, y0, scale, integer, nearest)) in
        cases.into_iter().enumerate()
    {
        let preset = PixelArtPreset2d::default()
            .with_integer_scaling(integer)
            .with_nearest_sampling(nearest);
        let canvas = WorldCanvas::from_pixel_art(preset).unwrap();
        let extent = Extent2d::new(width, height).unwrap();
        let window = Window::new(
            "canvas",
            WindowResolution::new(width, height).with_scale_factor(dpi),
        );
        let mut views = ExtractedViews::default();
        let original =
            window_camera_packet(extent, Some(canvas), Color::BLACK, Entity::PLACEHOLDER);
        views.push(ExtractedView {
            target: RenderTarget::Window(window.id),
            ..original.views()[0]
        });
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let packet = build_render_frame_packet_with_world_canvas(
            runtime.generation(),
            index as u64 + 1,
            Some(window.id),
            [&window],
            &views,
            Some(canvas),
        )
        .unwrap()
        .unwrap();
        runtime.finish().unwrap();
        let input = linear_capture(&world, packet);
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let pixels = target.draw(&mut renderer, &input).0;
        if let Some(dir) = std::env::var_os("NARA_TEST_READBACK_DIR") {
            crate::write_rgba8_png(
                std::path::PathBuf::from(dir).join(format!("canvas-{index}.png")),
                width,
                height,
                bytemuck::cast_slice(&pixels),
            );
        }
        for (i, pixel) in pixels.into_iter().enumerate() {
            let u = ((i as u32 % width) as f64 + 0.5 - x0) / scale;
            let v = ((i as u32 / width) as f64 + 0.5 - y0) / scale;
            let expected = if !(0.0..320.).contains(&u) || !(0.0..180.).contains(&v) {
                [0, 0, 0, 255]
            } else {
                let odd = |p: f64, last: f64| {
                    if nearest {
                        return p.floor() % 2.;
                    }
                    let texel = (p - 0.5).clamp(0., last);
                    if texel.floor() % 2. == 0. {
                        texel.fract()
                    } else {
                        1. - texel.fract()
                    }
                };
                let (a, b) = (odd(u, 319.), odd(v, 179.));
                let red = a * (1. - b) + (1. - a) * b;
                [
                    (red * 255.).round() as u8,
                    ((1. - red) * 255.).round() as u8,
                    0,
                    255,
                ]
            };
            assert!(
                pixel
                    .into_iter()
                    .zip(expected)
                    .all(|(a, b)| a.abs_diff(b) <= 1),
                "case {index} texel {u},{v} {pixel:?} vs {expected:?}"
            );
        }
    }
    for transpose in [false, true] {
        let (w, h) = if transpose { (180, 320) } else { (320, 180) };
        let mut reference = Vec::new();
        for (index, (width, height, nearest)) in [
            (320, 180, true),
            (640, 360, true),
            (640, 360, false),
            (604, 600, true),
            (624, 600, true),
            (604, 600, false),
            (624, 600, false),
        ]
        .into_iter()
        .enumerate()
        {
            let (width, height) = if transpose {
                (height, width)
            } else {
                (width, height)
            };
            let mut preset = PixelArtPreset2d::default()
                .with_integer_scaling(false)
                .with_nearest_sampling(nearest);
            preset.virtual_resolution = [w, h].into();
            let canvas = WorldCanvas::from_pixel_art(preset).unwrap();
            let extent = Extent2d::new(width, height).unwrap();
            let window = Window::new(
                "post canvas",
                WindowResolution::new(width, height).with_scale_factor(1.25),
            );
            let mut views = ExtractedViews::default();
            let original = window_camera_packet(extent, Some(canvas), Color::BLACK, camera);
            views.push(ExtractedView {
                target: RenderTarget::Window(window.id),
                ..original.views()[0]
            });
            let runtime = RuntimeInstance::start(App::new()).unwrap();
            let packet = build_render_frame_packet_with_world_canvas(
                runtime.generation(),
                index as u64 + 1,
                Some(window.id),
                [&window],
                &views,
                Some(canvas),
            )
            .unwrap()
            .unwrap();
            runtime.finish().unwrap();
            let mapping = packet.world_canvas().unwrap().mapping();
            let input = linear_capture(&world, packet);
            let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
            let (pixels, report) = target.draw_with_world(&mut renderer, &world, &input);
            assert!(
                report
                    .pass_ids(input.packet().target())
                    .contains(&PassId("nara.post.output"))
            );
            for effect in ["nara.bloom.extract", "nara.color_grading", "nara.fxaa"] {
                assert!(
                    report
                        .pass_ids(input.packet().target())
                        .contains(&PassId(effect)),
                    "missing {effect}"
                );
            }
            if !transpose && matches!(index, 3..=6) {
                write_readback_proof(
                    &format!("post-canvas-{width}-{nearest}.png"),
                    extent,
                    &[&pixels],
                );
            }
            if index == 0 {
                assert_ne!(pixels[0], pixels[1]);
                reference = pixels;
                continue;
            }
            let scale = width as f64 / w as f64;
            let scale = scale.min(height as f64 / h as f64);
            let x0 = (width as f64 - w as f64 * scale) * 0.5;
            let y0 = (height as f64 - h as f64 * scale) * 0.5;
            assert_eq!(
                mapping.physical_edges(),
                [x0, y0, width as f64 - x0, height as f64 - y0]
            );
            for (i, pixel) in pixels.iter().enumerate() {
                let point = [
                    (i as u32 % width) as f64 + 0.5,
                    (i as u32 / width) as f64 + 0.5,
                ];
                let Some([u, v]) = mapping.panel_to_target_physical(point) else {
                    assert_eq!(*pixel, [0, 0, 0, 255]);
                    continue;
                };
                if nearest {
                    assert_eq!(
                        *pixel,
                        reference[(v as u32 * w + u as u32) as usize],
                        "{point:?}"
                    );
                    continue;
                }
                let x = (u - 0.5).clamp(0., (w - 1) as f32);
                let y = (v - 0.5).clamp(0., (h - 1) as f32);
                for (c, &actual) in pixel.iter().enumerate() {
                    let row = |j: u32| {
                        let sample = |i: u32| reference[(j * w + i) as usize][c] as f32;
                        sample(x as u32) * (1. - x.fract()) + sample(x.ceil() as u32) * x.fract()
                    };
                    let expected =
                        row(y as u32) * (1. - y.fract()) + row(y.ceil() as u32) * y.fract();
                    assert!(
                        (actual as f32 - expected).abs() <= 1.01,
                        "{point:?}: {actual} vs {expected}"
                    );
                }
            }
        }
    }
    renderer.check_errors().unwrap();
}

const AFTER: PostProcessStage = PostProcessStage::AfterToneMapping;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn stock_effects_bind_only_their_uniform_range_in_oversized_pool_buffers() {
    struct SeedUniformPool;

    impl RenderPass for SeedUniformPool {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let size = context.device.limits().max_uniform_buffer_binding_size as usize;
            let bytes = vec![0; size.next_multiple_of(4) + 4];
            for _ in 0..4 {
                context.upload_buffer(
                    "oversized post-process uniforms",
                    wgpu::BufferUsages::UNIFORM,
                    &bytes,
                )?;
            }
            Ok(())
        }
    }

    let extent = Extent2d::new(8, 8).unwrap();
    let mut renderer = vulkan_renderer();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::rgb(0.5, 0.0, 0.0), camera);
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let seed = PassId("test.seed_stock_uniforms");
    renderer
        .passes_mut()
        .register_overlay(seed, SeedUniformPool)
        .unwrap();
    target.draw_with_world(
        &mut renderer,
        &world,
        &RenderInput::capture(&world, packet.clone()),
    );
    renderer.passes_mut().remove_overlay(seed).unwrap();

    let mask = upload_selection_mask(
        renderer.context(),
        extent,
        &std::array::from_fn::<_, 64, _>(|i| if i % 8 >= 4 { 255 } else { 0 }),
    );
    let outline = PassId("test.oversized_outline");
    renderer
        .passes_mut()
        .register_post_process(
            outline,
            AFTER,
            SelectionOutline::new(Color::rgb(0.0, 1.0, 0.0), move |_, _| Some(mask.clone())),
        )
        .unwrap();
    world.entity_mut(camera).insert((
        FxaaSettings::default(),
        ColorGradingSettings {
            saturation: 0.0,
            ..Default::default()
        },
    ));
    let (pixels, report) = target.draw_with_world(
        &mut renderer,
        &world,
        &RenderInput::capture(&world, packet.clone()),
    );
    for id in [outline, PassId("nara.fxaa"), PassId("nara.composite")] {
        assert!(report.pass_ids(packet.target()).contains(&id));
    }
    assert!(
        !report
            .pass_ids(packet.target())
            .contains(&PassId("nara.color_grading"))
    );
    assert!(pixels[0][0] > 0 && pixels[0][0] == pixels[0][1]);
    assert!(pixels[3][1] > pixels[3][0]);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn a_missing_or_unwritten_view_mask_has_no_gpu_cost() {
    struct DeclaresMaskOnly;

    impl RenderViewPass for DeclaresMaskOnly {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let descriptor =
                PooledTextureDescriptor::target(graph.extent(), wgpu::TextureFormat::R8Unorm);
            let (mask, first) = graph.shared_transient(
                "test.unwritten_mask",
                nara_render_core::gpu::GraphResourceKey::new("test", "unwritten_mask"),
                descriptor,
            )?;
            assert!(first);
            assert_eq!(
                graph.shared_transient(
                    "test.unwritten_mask",
                    nara_render_core::gpu::GraphResourceKey::new("test", "unwritten_mask"),
                    descriptor
                )?,
                (mask, true)
            );
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                PassId("test.clear"),
                nara_render_core::gpu::ViewStepId::new("main"),
                &[],
                &[color],
            );
            graph.set_scene_color(color);
            Ok(())
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: nara_render_core::gpu::ViewStepId,
            _: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            context.clear(Color::BLACK);
            Ok(())
        }
    }

    let extent = Extent2d::new(8, 8).unwrap();
    let packet = window_packet(extent, None, Color::BLACK);
    let input = linear_capture(&World::new(), packet);
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_2D,
            DeclaresMaskOnly,
        )
        .unwrap();
    for label in ["test.unwritten_mask", "test.absent_mask"] {
        renderer
            .passes_mut()
            .register_post_process(
                PassId(label),
                AFTER,
                SelectionOutline::from_view_mask(Color::WHITE, label),
            )
            .unwrap();
    }
    let (pixels, report) = target.draw(&mut renderer, &input);
    assert!(pixels.iter().all(|pixel| *pixel == [0, 0, 0, 255]));
    assert_eq!(renderer.texture_cache_stats(), TextureCacheStats::default());
    assert_no_native_creates(report.work);
    assert_eq!(report.draw_calls(input.packet().target()), 0);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_chain_preserves_canvas_and_overlays_for_eight_steady_frames() {
    let mut renderer = gpu();
    let gpu = renderer.context().clone();
    let raster = Extent2d::new(17, 17).unwrap();
    let physical = Extent2d::new(34, 50).unwrap();
    let canvas = WorldCanvas::new(raster.width, raster.height)
        .unwrap()
        .with_bar_color(Color::rgb(0.0, 0.0, 1.0))
        .unwrap();
    let mut world = World::new();
    let camera = world
        .spawn((
            BloomSettings {
                enabled: true,
                soft_knee: 0.0,
                mode: BloomMode::Classic,
                threshold: 2.0,
                intensity: 0.5,
                radius: 2.0,
            },
            ScreenFadeSettings {
                enabled: true,
                color: Color::BLACK,
                alpha: 0.25,
            },
            FxaaSettings::default(),
            VignetteSettings {
                enabled: true,
                intensity: 1.0,
                smoothness: 1.0,
                roundness: 0.0,
            },
        ))
        .id();
    let packet = window_camera_packet(
        physical,
        Some(canvas),
        Color::rgba(0.25, 0.5, 0.75, 0.5),
        camera,
    );
    let input = linear_capture(&world, packet.clone());
    let target = ReadbackTarget::new(&renderer, physical, wgpu::TextureFormat::Rgba8Unorm);
    let mut data = vec![0u8; (raster.width * raster.height) as usize];
    for row in data
        .chunks_exact_mut(raster.width as usize)
        .take(12)
        .skip(5)
    {
        row[5..12].fill(255);
    }
    let mask = upload_selection_mask(&gpu, raster, &data);
    let lut = (0..8)
        .map(|index| {
            let inverse = |bit| if index & bit == 0 { 255 } else { 0 };
            [inverse(1), inverse(4), inverse(2), 0]
        })
        .collect::<Vec<_>>();
    let mut lut = ColorGradingLut::try_new(2, lut).unwrap();
    lut.domain = LutDomain::Linear;
    world.entity_mut(camera).insert(ColorGradingSettings {
        lut: Some(lut),
        ..Default::default()
    });
    let passes = renderer.passes_mut();
    passes
        .register_post_process(
            PassId("test.outline"),
            AFTER,
            SelectionOutline::new(Color::rgb(1.0, 0.0, 0.0), move |_, _| Some(mask.clone())),
        )
        .unwrap();
    passes
        .register_overlay(
            EDITOR_PASS,
            editor_overlay(gpu.device(), target.texture.format()),
        )
        .unwrap();

    let (pixels, cold) = target.draw_with_world(&mut renderer, &world, &input);
    let at = |x, y| pixels[y * physical.width as usize + x];
    assert_eq!(at(0, 0), [0, 0, 255, 255]);
    assert_eq!(at(4, 4), [0, 255, 0, 255]);
    assert_eq!(at(8, 24), [191, 0, 0, 255]);
    assert_eq!(at(8, 24), at(9, 25));
    assert!(at(0, 8)[0] < at(16, 24)[0]);
    assert_eq!(at(0, 8)[3], at(16, 24)[3]);
    // The LUT remaps straight RGB, then the fade covers the grading and outline.
    assert!(
        at(16, 24)
            .into_iter()
            .zip([72, 24, 48, 159])
            .all(|(actual, expected)| actual.abs_diff(expected) <= 1)
    );
    assert_eq!(
        cold.work.created_texture_calls, 5,
        "two scene slots, two bloom slots, one LUT"
    );
    assert_eq!(cold.work.issued_texture_write_calls, 1);
    for _ in 0..8 {
        let (repeated, report) = target.draw_with_world(&mut renderer, &world, &input);
        assert_eq!(repeated, pixels);
        assert_no_native_creates(report.work);
        assert_eq!(report.work.issued_texture_write_calls, 0);
    }
    world.entity_mut(camera).insert(ScreenFadeSettings {
        enabled: true,
        color: Color::BLACK,
        alpha: 1.0,
    });
    let hidden = target
        .draw(&mut renderer, &linear_capture(&world, packet))
        .0;
    assert_eq!(hidden[0], at(0, 0));
    assert_eq!(hidden[4 * physical.width as usize + 4], at(4, 4));
    for (x, y) in [(8, 24), (16, 24), (0, 8)] {
        assert_eq!(hidden[y * physical.width as usize + x], [0, 0, 0, 255]);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan WGPU adapter"]
fn stock_effects_use_split_screen_viewports_for_taps_and_vignette() {
    let extent = Extent2d::new(18, 7).unwrap();
    let isolated = Extent2d::new(9, 7).unwrap();
    let left = ViewportRect::from_extent(isolated).unwrap();
    let right = ViewportRect::new(9, 0, 9, 7).unwrap();
    let mut world = World::new();
    let [left_camera, right_camera, reference_camera] = [(); 3].map(|()| world.spawn_empty().id());
    let split = linear_capture(
        &world,
        viewport_packet(
            extent,
            None,
            [
                (left_camera, left, ViewLoadOp::ClearViewport(Color::WHITE)),
                (right_camera, right, ViewLoadOp::ClearViewport(Color::WHITE)),
            ],
        ),
    );
    let reference = linear_capture(
        &world,
        window_camera_packet(isolated, None, Color::WHITE, reference_camera),
    );
    let left_id = split.packet().views()[0].id;
    let reference_id = reference.packet().views()[0].id;
    let left_scope = PostProcessViewScope::Views(vec![left_id, reference_id]);

    let mut renderer = vulkan_renderer();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let isolated_target = ReadbackTarget::new(&renderer, isolated, wgpu::TextureFormat::Rgba8Unorm);
    let pattern = PassId("test.split_effect_pattern");
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            pattern,
            TestPattern::new(
                r"
                @fragment fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
                    if p.x >= 9.0 {
                        return vec4f(0.0, 1.0, 0.0, 1.0);
                    }
                    let gray = select(0.0, 1.0, p.x >= p.y + 6.0);
                    return vec4f(vec3f(gray), 1.0);
                }",
            ),
        )
        .unwrap();
    let baseline = target.draw_with_world(&mut renderer, &world, &split).0;

    for camera in [left_camera, reference_camera] {
        world.entity_mut(camera).insert(FxaaSettings::default());
    }
    let antialiased = target.draw_with_world(&mut renderer, &world, &split).0;
    let reference_fxaa = isolated_target
        .draw_with_world(&mut renderer, &world, &reference)
        .0;
    for (split_row, reference_row) in antialiased
        .as_chunks::<18>()
        .0
        .iter()
        .zip(reference_fxaa.as_chunks::<9>().0.iter())
    {
        assert_eq!(&split_row[..9], reference_row);
    }
    // The diagonal meets the split at (8, 2). FXAA blends it without pulling in green
    // from the other view, including when the edge search interpolates across the split.
    let seam = 2 * 18 + 8;
    assert_eq!(baseline[seam], [255; 4]);
    assert!((1..255).contains(&antialiased[seam][0]));
    assert_eq!(antialiased[seam][..3], [antialiased[seam][0]; 3]);
    assert_eq!(max_lsb_outside(extent, left, &baseline, &antialiased), 0);
    for camera in [left_camera, reference_camera] {
        world.entity_mut(camera).remove::<FxaaSettings>();
    }

    let data: Vec<_> = (0..extent.height)
        .flat_map(|_| {
            (0..extent.width).map(|x| {
                if (2..4).contains(&x) || x >= 9 {
                    255
                } else {
                    0
                }
            })
        })
        .collect();
    let mask = upload_selection_mask(renderer.context(), extent, &data);
    let outline = PassId("test.split_outline");
    renderer
        .passes_mut()
        .register_post_process(
            outline,
            AFTER,
            SelectionOutline::new(Color::rgb(1.0, 0.0, 0.0), move |_, _| Some(mask.clone()))
                .with_view_scope(left_scope),
        )
        .unwrap();
    let outlined = target.draw_with_world(&mut renderer, &world, &split).0;
    assert_eq!(outlined[2 * 18 + 1], [255, 0, 0, 255]);
    assert_eq!(outlined[seam], baseline[seam]);
    assert_eq!(max_lsb_outside(extent, left, &baseline, &outlined), 0);
    assert!(renderer.passes_mut().remove_post_process(outline).is_some());
    assert!(renderer.passes_mut().remove_view_overlay(pattern).is_some());

    for camera in [left_camera, right_camera, reference_camera] {
        world.entity_mut(camera).insert(VignetteSettings {
            enabled: true,
            intensity: 1.0,
            smoothness: 1.0,
            roundness: 1.0,
        });
    }
    let split = RenderInput::capture(&world, split.packet().clone());
    let reference = RenderInput::capture(&world, reference.packet().clone());
    let vignetted = target.draw_with_world(&mut renderer, &world, &split).0;
    let reference_vignette = isolated_target
        .draw_with_world(&mut renderer, &world, &reference)
        .0;
    assert_eq!(reference_vignette[3 * 9 + 4], [255; 4]);
    assert!(reference_vignette[0][0] < 255);
    for (split_row, reference_row) in vignetted
        .as_chunks::<18>()
        .0
        .iter()
        .zip(reference_vignette.as_chunks::<9>().0.iter())
    {
        assert_eq!(&split_row[..9], reference_row);
        assert_eq!(&split_row[9..], reference_row);
    }
    write_readback_proof(
        "post-process-stock-split-screen.png",
        extent,
        &[&baseline, &antialiased, &outlined, &vignetted],
    );
    renderer.check_errors().unwrap();
}

fn upload_selection_mask(gpu: &GpuContext, extent: Extent2d, data: &[u8]) -> wgpu::TextureView {
    let mask = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("test selection mask"),
        size: size(extent),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    gpu.queue().write_texture(
        mask.as_image_copy(),
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(extent.width),
            rows_per_image: Some(extent.height),
        },
        size(extent),
    );
    mask.create_view(&Default::default())
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_passes_read_scene_radiance_before_and_display_linear_after_tone_mapping() {
    struct ScaleColor {
        scale: f32,
        pipeline: Option<wgpu::RenderPipeline>,
    }

    impl PostProcessPass for ScaleColor {
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            bindings: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let source = bindings.read(0)?.target.view;
            assert_ne!(source.texture(), context.target.view.texture());
            let pipeline = self.pipeline.get_or_insert_with(|| {
                let shader = format!(
                    r"
                    @group(0) @binding(0) var source: texture_2d<f32>;
                    @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {{
                        let color = textureLoad(source, vec2i(pixel.xy), 0);
                        return vec4f(color.rgb * {:?}, color.a);
                    }}",
                    self.scale
                );
                test_pipeline(context.device, context.target.format, &shader)
            });
            let source = context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &pipeline.get_bind_group_layout(0),
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(source),
                    }],
                });
            let mut pass = context.begin_color_pass(
                "test scale post process",
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &source, &[]);
            pass.draw(0..3, 0..1);
            Ok(())
        }
    }

    let extent = Extent2d::new(1, 1).unwrap();
    let mut world = World::new();
    let camera = world.spawn(HdrSettings::aces()).id();
    let input = |value| {
        linear_capture(
            &world,
            window_camera_packet(extent, None, Color::rgba(value, value, value, 0.5), camera),
        )
    };
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let mapped = target.draw(&mut renderer, &input(1.0)).0[0];
    let passes = renderer.passes_mut();
    passes
        .register_post_process(
            PassId("test.display_scale"),
            AFTER,
            ScaleColor {
                scale: 0.5,
                pipeline: None,
            },
        )
        .unwrap();
    passes
        .register_post_process(
            PassId("test.scene_scale"),
            PostProcessStage::BeforeToneMapping,
            ScaleColor {
                scale: 0.125,
                pipeline: None,
            },
        )
        .unwrap();
    let actual = target.draw(&mut renderer, &input(8.0)).0[0];
    assert_eq!(mapped[3], actual[3]);
    for channel in 0..3 {
        assert!((15..120).contains(&mapped[channel]));
        assert!(actual[channel].abs_diff(mapped[channel].div_ceil(2)) <= 1);
    }
    renderer.check_errors().unwrap();
}

fn overlay_only_packet(extent: Extent2d) -> RenderFramePacket {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    nara_render_core::runtime_integration::build_window_overlay_frame_packet(
        runtime.generation(),
        1,
        nara_render_core::RenderWindowPacket {
            id: nara_window::WindowId::new(2),
            resolution: WindowResolution::new(extent.width, extent.height),
            present_mode: Default::default(),
        },
        None,
    )
    .unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_post_process_skips_overlay_only_targets_by_default() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    use nara_render_core::shader::PostProcessShaderAsset;

    let extent = Extent2d::new(1, 1).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let packet = overlay_only_packet(extent)
        .with_image_target(image)
        .unwrap();
    let overlay_target = packet.logical_target();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let with_view = window_camera_packet(extent, None, Color::WHITE, camera)
        .with_image_target(image)
        .unwrap();
    assert_ne!(overlay_target, with_view.logical_target());
    let shader = PostProcessShaderAsset::from_wgsl(
        r"
        @group(0) @binding(0) var source: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
            return vec4f(1.0, 0.0, 0.0, 1.0);
        }",
    )
    .unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    world.init_resource::<Assets<PostProcessShaderAsset>>();
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, shader);

    world
        .entity_mut(camera)
        .insert(CustomPostProcess::new(handle, AFTER));
    let mut renderer = gpu();
    let input = RenderInput::capture(&world, packet);
    let with_view = RenderInput::capture(&world, with_view);
    let context = renderer.context().clone();
    let render = |renderer: &mut Renderer, input: &RenderInput| {
        let (output, report) = renderer.render_to_image(&world, input).unwrap();
        assert!(report.presented_packet(input.packet().target()).is_some());
        let pixel = read(
            context.device(),
            context.queue(),
            output.native_texture().unwrap(),
            extent,
        )[0];
        (pixel, report.draw_calls(input.packet().target()))
    };

    assert_eq!(render(&mut renderer, &input).1, 0);
    assert_eq!(render(&mut renderer, &with_view).0, [255, 0, 0, 255]);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_post_process_retains_the_last_good_effect_during_rejection() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    use nara_render_core::{material::MaterialParameters, shader::PostProcessShaderAsset};

    #[derive(MaterialParameters)]
    struct Tint {
        #[material(id = "rgba")]
        rgba: glam::Vec4,
    }

    #[derive(MaterialParameters)]
    struct OtherTint {
        #[material(id = "other")]
        other: glam::Vec4,
    }

    let good = PostProcessShaderAsset::from_wgsl(
        r"
        @group(0) @binding(0) var source: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        struct Tint { rgba: vec4f }
        @group(0) @binding(2) var<uniform> tint: Tint;
        @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
            return tint.rgba;
        }",
    )
    .unwrap();
    let incompatible =
        PostProcessShaderAsset::from_wgsl(good.wgsl().replace("rgba", "renamed")).unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    let mut world = World::new();
    world.init_resource::<Assets<PostProcessShaderAsset>>();
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, incompatible.clone());

    let extent = Extent2d::new(1, 1).unwrap();
    let camera = world
        .spawn(
            CustomPostProcess::new(handle, AFTER)
                .with_parameters(&Tint {
                    rgba: glam::Vec4::new(1.0, 0.0, 0.0, 1.0),
                })
                .unwrap(),
        )
        .id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let view = packet.views()[0].id;
    let input = RenderInput::capture(&world, packet);
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let error = |renderer: &Renderer, world: &World| {
        renderer
            .passes()
            .custom_post_process_error(view, world.get::<CustomPostProcess>(camera).unwrap())
            .map(|error| error.to_string())
    };
    let render_report = |renderer: &mut Renderer, world: &World| {
        renderer.render_to_view(
            world,
            &input,
            RenderTargetView {
                view: &target.view,
                format: target.texture.format(),
                extent,
            },
        )
    };
    let render = |renderer: &mut Renderer, world: &World| {
        let report = render_report(renderer, world).unwrap();
        let gpu = renderer.context();
        (
            read(gpu.device(), gpu.queue(), &target.texture, extent)[0],
            report.work,
        )
    };
    for _ in 0..2 {
        assert!(
            matches!(render_report(&mut renderer, &world), Err(WgpuRenderError::Validation(message)) if message.contains("renamed"))
        );
        assert!(error(&renderer, &world).is_some_and(|message| message.contains("renamed")));
    }
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, good.clone());
    let red = [255, 0, 0, 255];
    assert_eq!(render(&mut renderer, &world).0, red);
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, incompatible.clone());
    assert_eq!(render(&mut renderer, &world).0, red);
    let tint = Tint {
        rgba: glam::Vec4::new(0.0, 1.0, 0.0, 1.0),
    };
    let green = [0, 255, 0, 255];
    let rejection = error(&renderer, &world).unwrap();
    assert!(rejection.contains("renamed"));
    world
        .get_mut::<CustomPostProcess>(camera)
        .unwrap()
        .set_parameters(&tint)
        .unwrap();
    assert_eq!(
        error(&renderer, &world).as_deref(),
        Some(rejection.as_str())
    );
    for _ in 0..8 {
        let (pixel, work) = render(&mut renderer, &world);
        assert_eq!(pixel, green);
        assert_no_native_creates(work);
    }

    world
        .get_mut::<CustomPostProcess>(camera)
        .unwrap()
        .set_parameters(&OtherTint {
            other: glam::Vec4::new(0.0, 0.0, 1.0, 1.0),
        })
        .unwrap();
    assert_eq!(render(&mut renderer, &world).0, green);
    world
        .get_mut::<CustomPostProcess>(camera)
        .unwrap()
        .set_parameters(&tint)
        .unwrap();

    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .remove(handle);
    assert_eq!(render(&mut renderer, &world).0, [0, 0, 0, 255]);
    assert!(error(&renderer, &world).is_none());
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, incompatible.clone());
    assert!(
        matches!(render_report(&mut renderer, &world), Err(WgpuRenderError::Validation(message)) if message.contains("renamed"))
    );
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, good);
    let (pixel, work) = render(&mut renderer, &world);
    assert_eq!(pixel, green);
    assert_no_native_creates(work);
    {
        let mut shaders = world.resource_mut::<Assets<PostProcessShaderAsset>>();
        shaders.remove(handle);
        shaders.insert(handle, incompatible);
    }
    assert!(
        matches!(render_report(&mut renderer, &world), Err(WgpuRenderError::Validation(message)) if message.contains("renamed"))
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_post_process_checks_binding_capacity_before_creating_a_candidate() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    use nara_render_core::{
        gpu::GpuDeviceRequirements, material::MaterialParameters, shader::PostProcessShaderAsset,
    };

    #[derive(MaterialParameters)]
    struct Tint {
        #[material(id = "rgba")]
        rgba: glam::Vec4,
    }

    let source = r"
        @group(0) @binding(0) var source: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
            return vec4f(1.0, 0.0, 0.0, 1.0);
        }";
    let gpu = crate::gpu::isolated_gpu(
        None,
        GpuDeviceRequirements {
            required_limits: wgpu::Limits {
                max_bindings_per_bind_group: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let extent = Extent2d::new(1, 1).unwrap();
    let mut world = World::new();
    let handle = allocate_anonymous_handle().unwrap();
    world.init_resource::<Assets<PostProcessShaderAsset>>();
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, PostProcessShaderAsset::from_wgsl(source).unwrap());
    let camera = world.spawn(CustomPostProcess::new(handle, AFTER)).id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let view = packet.views()[0].id;
    let frame = RenderInput::capture(&world, packet);
    let mut renderer = Renderer::new(gpu);
    register_stock_post_process(renderer.passes_mut());
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let draw = |renderer: &mut Renderer, world: &World| {
        target.draw_with_world(renderer, world, &frame).0[0]
    };
    assert_eq!(draw(&mut renderer, &world), [255, 0, 0, 255]);

    let with_uniform = source.replace("@fragment", "struct Tint { rgba: vec4f }\n@group(0) @binding(2) var<uniform> tint: Tint;\n@fragment").replace("vec4f(1.0, 0.0, 0.0, 1.0)", "tint.rgba");
    let with_uniform = PostProcessShaderAsset::from_wgsl(with_uniform).unwrap();
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, with_uniform);
    world
        .get_mut::<CustomPostProcess>(camera)
        .unwrap()
        .set_parameters(&Tint {
            rgba: glam::Vec4::ONE,
        })
        .unwrap();
    for _ in 0..2 {
        assert_eq!(draw(&mut renderer, &world), [255, 0, 0, 255]);
        assert!(matches!(
            renderer
                .passes()
                .custom_post_process_error(view, world.get::<CustomPostProcess>(camera).unwrap()),
            Some(WgpuRenderError::Capacity(_))
        ));
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fxaa_softens_a_diagonal_world_edge() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let input = RenderInput::capture(&world, packet);
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.diagonal"),
            TestPattern::new(
                r"
                @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                    let gray = select(0.0, 1.0, pixel.x >= pixel.y);
                    return vec4f(vec3f(gray), 1.0);
                }",
            ),
        )
        .unwrap();
    let baseline = target.draw_with_world(&mut renderer, &world, &input).0;
    world.entity_mut(camera).insert(FxaaSettings::default());
    let filtered = target.draw_with_world(&mut renderer, &world, &input).0;
    let edge = 8 * 17 + 8;
    assert_eq!(baseline[edge], [255; 4]);
    assert_eq!(baseline[edge - 1], [0, 0, 0, 255]);
    assert!((1..255).contains(&filtered[edge][0]));
    assert!((1..255).contains(&filtered[edge - 1][0]));
    assert_eq!(filtered[16], baseline[16]);
    assert_eq!(filtered[16 * 17], baseline[16 * 17]);
    assert!(filtered.iter().all(|pixel| pixel[3] == 255));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fxaa_softens_black_coverage_edges_in_a_translucent_image() {
    let extent = Extent2d::new(17, 17).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera)
        .with_image_target(image)
        .unwrap();
    let input = RenderInput::capture(&world, packet);
    let mut renderer = gpu();
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.coverage"),
            TestPattern::new(
                r"
            @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                let a = select(0.0, select(0.5, 1.0, pixel.x >= pixel.y + 4.0),
                    pixel.x >= pixel.y);
                return vec4f(0.0, 0.0, 0.0, a);
            }",
            ),
        )
        .unwrap();
    let context = renderer.context().clone();
    let render = |renderer: &mut Renderer, world: &World| {
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read(
            context.device(),
            context.queue(),
            output.native_texture().unwrap(),
            extent,
        );
        (pixels, report)
    };
    let baseline = render(&mut renderer, &world).0;
    world.entity_mut(camera).insert(FxaaSettings::default());
    let filtered = render(&mut renderer, &world).0;
    for (x, low, high) in [(6, 0, 128), (10, 128, 255)] {
        let edge = 6 * 17 + x;
        assert!(baseline[edge - 1][3].abs_diff(low) <= 1);
        assert!(baseline[edge][3].abs_diff(high) <= 1);
        for pixel in &filtered[edge - 1..=edge] {
            assert!(
                (low + 1..high).contains(&pixel[3]),
                "coverage edge at x={x}: {pixel:?}"
            );
            assert_eq!(pixel[..3], [0; 3]);
        }
    }
    assert_eq!(filtered[16], baseline[16]);
    assert_eq!(filtered[16 * 17], baseline[16 * 17]);
    for _ in 0..8 {
        let (repeat, report) = render(&mut renderer, &world);
        assert_eq!(repeat, filtered);
        assert_no_native_creates(report.work);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fxaa_falls_back_when_the_dominant_metric_cannot_filter() {
    const SIDE: u32 = 17;
    let extent = Extent2d::new(SIDE, SIDE).unwrap();
    let renderer = gpu();
    let draw = fxaa_shader_readback(&renderer, extent);
    let center = (8 * SIDE + 8) as usize;
    for dominant_luma in [true, false] {
        let mut texels = (0..SIDE)
            .flat_map(|y| {
                (0..SIDE).map(move |x| -> [u16; 4] {
                    let (luma, alpha) = if dominant_luma {
                        (0, if x >= y { 0x3c00 } else { 0x3400 })
                    } else {
                        (if x >= y { 0x3000 } else { 0x2400 }, 0x3c00)
                    };
                    [luma, luma, luma, alpha]
                })
            })
            .collect::<Vec<_>>();
        // The strongest contrast is an isolated center pixel with a zero corner gradient.
        // The weaker contrast is a diagonal edge whose direction still crosses the pixel.
        if dominant_luma {
            texels[center][..3].fill(0x3c00);
        } else {
            texels[center][3] = 0x3000;
        }
        let pixel = draw(&texels)[center];
        if dominant_luma {
            assert!((0x3401..0x3c00).contains(&pixel[3]), "coverage: {pixel:x?}");
        } else {
            assert!((0x2401..0x3000).contains(&pixel[0]), "luma: {pixel:x?}");
        }
    }

    // The luma gradient is nonzero here, but its taps stay on the flat center row.
    let flat_row = (0..SIDE)
        .flat_map(|y| {
            (0..SIDE).map(move |x| {
                let alpha = if y < 8 && x >= 8 { 0x3c00 } else { 0x3800 };
                [u16::from(y < 8) * 0x3800, 0, 0, alpha]
            })
        })
        .collect::<Vec<_>>();
    let pixel = draw(&flat_row)[center];
    assert!((0x3801..0x3c00).contains(&pixel[3]), "flat row: {pixel:x?}");
    renderer.context().check_signal(&mut 0).unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fxaa_checks_wide_taps_against_both_local_ranges() {
    const SIDE: usize = 17;
    let extent = Extent2d::new(SIDE as u32, SIDE as u32).unwrap();
    let renderer = gpu();
    let draw = fxaa_shader_readback(&renderer, extent);
    let center = 8 * SIDE + 8;
    for (luma_edge, distance) in [(true, 4), (false, 4), (true, 1), (false, 1)] {
        let outlier = center + distance;
        let mut texels: Vec<_> = (0..SIDE)
            .flat_map(|y| {
                let (luma, alpha) = if luma_edge {
                    (u16::from(y <= 8) * 0x3800, 0x3c00)
                } else {
                    (0, if y <= 8 { 0x3c00 } else { 0x3800 })
                };
                [[luma, luma, luma, alpha]; SIDE]
            })
            .collect();
        if luma_edge {
            texels[outlier][3] = 0x3800;
        } else {
            texels[outlier][..3].fill(0x3c00);
        }
        assert_eq!(
            draw(&texels)[center],
            texels[center],
            "luma edge: {luma_edge}, distance: {distance}"
        );
    }
    renderer.context().check_signal(&mut 0).unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fxaa_clamps_hdr_highlights_before_interpolating_taps() {
    let extent = Extent2d::new(17, 17).unwrap();
    let renderer = gpu();
    let draw = fxaa_shader_readback(&renderer, extent);
    let mut finite = (0..17)
        .flat_map(|y| {
            (0..17).map(move |x| {
                let step = u16::from(x >= y) * 0x3c00;
                [step, step, 0, 0x3c00]
            })
        })
        .collect::<Vec<_>>();
    let peak = 8 * 17 + 8;
    finite[peak] = [0x7bff, 0, 0, 0x3c00];
    finite[peak + 1] = [0; 4];
    let mut nonfinite = finite.clone();
    nonfinite[peak] = [0x7c00, 0xfc00, 0x7e00, 0x7c00];
    nonfinite[peak + 1][3] = 0xfe00;
    let bounded = draw(&finite);
    assert_eq!(draw(&nonfinite), bounded);
    assert!((1..0x3c00).contains(&bounded[5 * 17 + 5][1]));
    renderer.context().check_signal(&mut 0).unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn vignette_sanitizes_nonfinite_color_before_darkening() {
    let extent = Extent2d::new(3, 3).unwrap();
    let mut renderer = gpu();
    let mut world = World::new();
    let camera = world
        .spawn(VignetteSettings {
            enabled: true,
            intensity: 1.0,
            smoothness: 0.0,
            roundness: 0.0,
        })
        .id();
    let input = RenderInput::capture(
        &world,
        window_camera_packet(extent, None, Color::BLACK, camera),
    );
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.nonfinite"),
            TestPattern::new(
                r"
        @fragment fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
            let exponent = u32(p.w) * 0x7f800000u;
            return bitcast<vec4f>(vec4u(exponent, exponent | 0x80000000u, exponent | 1u, exponent));
        }",
            ),
        )
        .unwrap();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let (pixels, _) = target.draw_with_world(&mut renderer, &world, &input);
    assert_eq!(pixels[4], [255, 0, 0, 255]);
    assert_eq!(pixels[0], [0, 0, 0, 255]);
    renderer.check_errors().unwrap();
}

fn fxaa_shader_readback(
    renderer: &Renderer,
    extent: Extent2d,
) -> impl Fn(&[[u16; 4]]) -> Vec<[u16; 4]> + use<'_> {
    let settings = nara_render_core::gpu::FxaaSettings::default();
    stock_shader_readback(
        renderer,
        extent,
        "fs_fxaa",
        [
            settings.edge_threshold,
            settings.edge_threshold_min,
            settings.max_span_px,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
        ],
    )
}

fn stock_shader_readback<'a>(
    renderer: &'a Renderer,
    extent: Extent2d,
    fragment: &str,
    parameters: [f32; 8],
) -> impl Fn(&[[u16; 4]]) -> Vec<[u16; 4]> + use<'a> {
    let gpu = renderer.context();
    let device = gpu.device();
    let target = ReadbackTarget::new(renderer, extent, wgpu::TextureFormat::Rgba16Float);
    let source = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test stock effect source"),
        size: size(extent),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let pipeline = fullscreen_test_pipeline(
        device,
        target.texture.format(),
        nara_post_process::shader::builtin::POST_EFFECTS,
        ["vs_main", fragment],
    );
    let view = source.create_view(&Default::default());
    let viewport = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 16,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    gpu.queue().write_buffer(
        &viewport,
        0,
        bytemuck::bytes_of(&[0, 0, extent.width, extent.height]),
    );
    let mut padded = [0.0f32; 20];
    padded[..8].copy_from_slice(&parameters);
    let params = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: size_of_val(&padded) as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    gpu.queue()
        .write_buffer(&params, 0, bytemuck::bytes_of(&padded));
    let entries = [
        wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&view),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: params.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 6,
            resource: viewport.as_entire_binding(),
        },
    ];
    let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    move |texels| {
        gpu.queue().write_texture(
            source.as_image_copy(),
            bytemuck::cast_slice(texels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(extent.width * 8),
                rows_per_image: Some(extent.height),
            },
            size(extent),
        );
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut pass = nara_render_core::gpu::begin_color_pass(
            &mut encoder,
            &target.view,
            "test stock effect",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);

        // Inspect the half-float channels directly. An unorm render target can hide NaN.
        let row_bytes = extent.width * 8;
        let stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride) * u64::from(extent.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            target.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            size(extent),
        );
        let submission = gpu.queue().submit([encoder.finish()]);
        gpu.check_signal(&mut 0).unwrap();
        let (mapped, received) = mpsc::channel();
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = mapped.send(result);
        });
        wait(device, submission);
        received
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        slice
            .get_mapped_range()
            .unwrap()
            .chunks_exact(stride as usize)
            .flat_map(|row| bytemuck::cast_slice::<u8, [u16; 4]>(&row[..row_bytes as usize]))
            .copied()
            .collect()
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn vignette_dims_hdr_highlights_in_the_sdr_chain() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut renderer = gpu();
    let mut world = World::new();
    let camera = world
        .spawn(VignetteSettings {
            enabled: true,
            intensity: 1.0,
            smoothness: 1.0,
            roundness: 0.0,
        })
        .id();
    let input = RenderInput::capture(
        &world,
        window_camera_packet(extent, None, Color::rgb(4.0, 4.0, 4.0), camera),
    );
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let pixels = target.draw(&mut renderer, &input).0;
    assert_eq!(pixels[8 * 17 + 8], [255; 4]);
    assert!((0..128).contains(&pixels[0][0]));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn cas_sharpens_midtones_only_when_requested() {
    let extent = Extent2d::new(16, 8).unwrap();
    let mut renderer = vulkan_renderer();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.cas_edge"),
            TestPattern::new(
                r"
            @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                // Keep both plateaus exactly representable in binary16 and off UNORM8 half steps.
                return vec4f(vec3f(select(0.3125, 0.5625, pixel.x >= 8.0)), 1.0);
            }
        ",
            ),
        )
        .unwrap();
    let mut world = World::new();
    let camera = world.spawn(SharpenSettings::default()).id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let draw = |renderer: &mut Renderer, world: &World| {
        let input = linear_capture(world, packet.clone());
        target.draw_with_world(renderer, world, &input)
    };
    let (default, _) = draw(&mut renderer, &world);
    world
        .get_mut::<SharpenSettings>(camera)
        .unwrap()
        .sharpen_strength = 1.0;
    let (sharp, _) = draw(&mut renderer, &world);
    assert!(sharp[7][0] + 4 < default[7][0]);
    assert!(sharp[8][0] > default[8][0] + 4);
    assert_eq!(sharp[2], default[2]);
    assert_eq!(sharp[14], default[14]);
    assert!(sharp.iter().all(|pixel| pixel[3] == 255));
    let (steady, report) = draw(&mut renderer, &world);
    assert_eq!(steady, sharp);
    assert_no_native_creates(report.work);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn srgb_output_dithers_sub_code_dark_values_and_preserves_endpoints() {
    // Sample enough of the dither distribution to measure its tails across sRGB encoders.
    let extent = Extent2d::new(64, 64).unwrap();
    let mut renderer = vulkan_renderer();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut world = World::new();
    let camera = world
        .spawn(SharpenSettings {
            enabled: true,
            sharpen_strength: 1.0,
        })
        .id();
    // The green channel falls between sRGB codes 8 and 9. A flat field stays flat through CAS.
    let packet = window_camera_packet(
        extent,
        None,
        Color::rgb(0.0, 8.5 / (255.0 * 12.92), 1.0),
        camera,
    );
    let input = RenderInput::capture(&world, packet);
    let (pixels, _) = target.draw_with_world(&mut renderer, &world, &input);
    let mut green_codes = [0; 4];
    for &[r, g, b, a] in &pixels {
        assert_eq!([r, b, a], [0, 255, 255]);
        assert!((7..=10).contains(&g), "unexpected green code {g}");
        green_codes[usize::from(g - 7)] += 1;
    }
    assert!(
        green_codes[1..=2]
            .iter()
            .all(|count| (pixels.len() / 3..pixels.len() * 2 / 3).contains(count)),
        "{green_codes:?}"
    );
    // Allow the half-float raster and hardware sRGB rounding to shift the extreme tails.
    assert!(
        green_codes[0] + green_codes[3] <= pixels.len() / 20,
        "{green_codes:?}"
    );
    let (steady, report) = target.draw_with_world(&mut renderer, &world, &input);
    assert_eq!(steady, pixels);
    assert_no_native_creates(report.work);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn raw_image_keeps_independent_channels_when_a_view_requests_hdr() {
    struct HdrView(bool);

    impl RenderViewPass for HdrView {
        fn needs_hdr(&self) -> bool {
            true
        }

        fn requires_linear_scene(&self) -> bool {
            self.0
        }

        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            if self.0 {
                assert_eq!(graph.format(), wgpu::TextureFormat::Rgba16Float);
            }
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                PassId("test.raw_channels"),
                nara_render_core::gpu::ViewStepId::new("main"),
                &[],
                &[color],
            );
            graph.set_scene_color(color);
            Ok(())
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: nara_render_core::gpu::ViewStepId,
            _: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            let pass = context.begin_color_pass(
                "test raw channels",
                wgpu::LoadOp::Clear(wgpu::Color {
                    r: 1.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.25,
                }),
            );
            drop(pass);
            Ok(())
        }
    }

    let extent = Extent2d::new(1, 1).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let window = window_packet(extent, None, Color::BLACK);
    let world = World::new();
    let mut renderer = gpu();
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_2D, HdrView(false))
        .unwrap();
    let render = |renderer: &mut Renderer, mode| {
        let packet = window
            .with_image_target(image.with_post_process_mode(mode))
            .unwrap();
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        let gpu = renderer.context();
        read(
            gpu.device(),
            gpu.queue(),
            output.native_texture().unwrap(),
            extent,
        )[0]
    };
    assert_eq!(
        render(&mut renderer, PostProcessMode::Disabled),
        [255, 0, 0, 64]
    );
    let inherited = render(&mut renderer, PostProcessMode::Inherit);
    assert!(inherited[0].abs_diff(137) <= 1);
    assert_eq!(inherited[1..], [0, 0, 64]);
    renderer
        .passes_mut()
        .view_pass_mut::<HdrView>(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap()
        .0 = true;
    assert_eq!(
        render(&mut renderer, PostProcessMode::Disabled),
        [255, 0, 0, 64]
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn srgb_identity_lut_preserves_dark_tones_and_reuses_texture_on_edit() {
    let extent = Extent2d::new(29, 2).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let input = RenderInput::capture(
        &world,
        window_camera_packet(extent, None, Color::BLACK, camera),
    );
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8UnormSrgb);
    let identity = (0u32..4096)
        .map(|index| {
            let axis = |shift: u32| (((index >> shift) & 15) * 17) as u8;
            [axis(0), axis(4), axis(8), 255]
        })
        .collect::<Vec<_>>();
    let passes = renderer.passes_mut();
    passes
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.dark_ramp"),
            TestPattern::new(
                r"
        fn decode(v: f32) -> f32 {
            return select(pow((v + 0.055) / 1.055, 2.4), v / 12.92, v <= 0.04045);
        }
        @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
            let encoded = (floor(pixel.x) + 4.0) / 255.0;
            return vec4f(decode(encoded), decode(encoded * 0.5), decode(encoded + 0.05), 1.0);
        }",
            ),
        )
        .unwrap();
    let baseline = target.draw_with_world(&mut renderer, &world, &input).0;
    world.entity_mut(camera).insert(ColorGradingSettings {
        lut: Some(ColorGradingLut::try_new(16, identity).unwrap()),
        ..Default::default()
    });
    let (graded, report) = target.draw_with_world(&mut renderer, &world, &input);
    assert_eq!(report.work.issued_texture_write_calls, 1);
    // The post-process output applies triangular 8-bit sRGB dithering (-1..+1 LSB) on top of
    // the 16^3 trilinear LUT, so exact integer red steps stay within 1 LSB while fractional
    // green/blue channels may land up to 2 LSB from the undithered baseline in the extreme tails.
    let mut extreme_tail_channels = 0usize;
    for (x, (graded, baseline)) in graded.iter().zip(&baseline).enumerate() {
        assert!(graded[0].abs_diff((x % 29 + 4) as u8) <= 1);
        for (&a, &b) in graded.iter().zip(baseline) {
            let diff = a.abs_diff(b);
            assert!(
                diff <= 2,
                "pixel {x}: graded={graded:?} baseline={baseline:?}"
            );
            if diff == 2 {
                extreme_tail_channels += 1;
            }
        }
    }
    assert!(
        extreme_tail_channels <= graded.len() * 4 / 20,
        "too many dither tails ({extreme_tail_channels}) across {} channels",
        graded.len() * 4
    );
    assert!(
        graded[..29]
            .windows(2)
            .all(|pair| pair[0][0] <= pair[1][0] + 1)
    );
    world.get_mut::<ColorGradingSettings>(camera).unwrap().lut =
        Some(ColorGradingLut::try_new(16, vec![[0, 0, 0, 255]; 4096]).unwrap());
    let (changed, report) = target.draw_with_world(&mut renderer, &world, &input);
    assert_no_native_creates(report.work);
    assert_eq!(report.work.issued_texture_write_calls, 1);
    assert!(changed.iter().all(|pixel| *pixel == [0, 0, 0, 255]));
    for _ in 0..8 {
        let (steady, report) = target.draw_with_world(&mut renderer, &world, &input);
        assert_eq!(steady, changed);
        assert_no_native_creates(report.work);
        assert_eq!(report.work.issued_texture_write_calls, 0);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn five_dual_lut_views_keep_ten_distinct_luts_resident() {
    let extent = Extent2d::new(32, 32).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut renderer = gpu();
    let mut world = World::new();
    let mut views = ExtractedViews::default();
    let images = std::array::from_fn::<_, 5, _>(|i| {
        let lut = |value| ColorGradingLut::try_new(2, [[value, 0, 0, 255]; 8]).unwrap();
        let settings =
            ColorGradingSettings::with_lut_blend(lut(i as u8 * 2), lut(i as u8 * 2 + 1), 0.0);
        let camera_entity = world.spawn(settings).id();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::WHITE),
        });
        image
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 1..=8 {
        let mut builder = RenderFrameBuilder::new(generation, index, &views);
        for image in images {
            builder.add_image(image);
        }
        let output = renderer
            .render_frame(&world, &builder.build().unwrap(), &[])
            .unwrap();
        assert_eq!(output.images.len(), 5);
        let work = output.report.work;
        if index == 1 {
            assert_eq!(work.issued_texture_write_calls, 10);
        } else if index >= 4 {
            assert_no_native_creates(work);
            assert_eq!(work.issued_texture_write_calls, 0);
        }
        nara_render_core::gpu::poll_gpu(
            renderer.context(),
            output.report.submission.clone(),
            std::time::Duration::from_secs(30),
        )
        .unwrap();
    }
    renderer.check_errors().unwrap();
}

struct TestPattern {
    fragment: &'static str,
    target: Option<RenderTarget>,
    pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
}

impl TestPattern {
    fn new(fragment: &'static str) -> Self {
        Self {
            fragment,
            target: None,
            pipeline: None,
        }
    }
}

impl RenderPass for TestPattern {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if self
            .target
            .is_some_and(|target| target != context.frame.logical_target())
        {
            return Ok(());
        }
        let format = context.target.format;
        if self
            .pipeline
            .as_ref()
            .is_some_and(|(cached, _)| *cached != format)
        {
            self.pipeline = None;
        }
        let (_, pipeline) = self
            .pipeline
            .get_or_insert_with(|| (format, test_pipeline(context.device, format, self.fragment)));
        let mut pass = context.begin_color_pass("test world pattern", wgpu::LoadOp::Load);
        pass.set_pipeline(pipeline);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn outline_reads_a_declared_mask_image_in_the_same_submission() {
    let extent = Extent2d::new(17, 17).unwrap();
    let image =
        || RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mask = image().with_post_process_mode(PostProcessMode::Disabled);
    let consumer = image();
    let consumer_target = RenderTarget::Image(consumer.image());
    let mask_target = RenderTarget::Image(mask.image());
    let mut world = World::new();
    let camera = world
        .spawn((
            HdrSettings::aces(),
            FxaaSettings::default(),
            ScreenFadeSettings {
                enabled: true,
                color: Color::BLACK,
                alpha: 0.25,
            },
            VignetteSettings {
                enabled: true,
                intensity: 1.0,
                smoothness: 1.0,
                roundness: 0.0,
            },
        ))
        .id();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let build = |mask: RenderImagePacket| {
        let mut views = ExtractedViews::default();
        for (image, clear) in [(mask, Color::BLACK), (consumer, Color::WHITE)] {
            let packet = window_camera_packet(
                image.extent(),
                None,
                clear,
                if image == consumer {
                    camera
                } else {
                    Entity::PLACEHOLDER
                },
            );
            views.push(ExtractedView {
                target: RenderTarget::Image(image.image()),
                ..packet.views()[0]
            });
        }
        let mut builder = RenderFrameBuilder::new(generation, 1, &views);
        builder.add_image(consumer);
        builder.add_image(mask);
        builder.add_dependency(RenderTargetDependency {
            producer: mask.image(),
            consumer: consumer_target,
        });
        builder.build().unwrap()
    };
    let batch = build(mask);
    let mut renderer = gpu();
    let context = renderer.context().clone();
    let mut pattern = TestPattern::new(
        r"
        @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
            return vec4f(select(0.0, 1.0, pixel.x >= 8.0), 0.0, 0.0, 1.0);
        }",
    );
    pattern.target = Some(mask_target);
    let mut diagonal = TestPattern::new(
        r"
        @fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
            let gray = select(0.0, 1.0, pixel.x >= pixel.y - 5.0);
            return vec4f(vec3f(gray), 1.0);
        }",
    );
    diagonal.target = Some(consumer_target);
    let passes = renderer.passes_mut();
    passes
        .register_view_overlay(ViewDimension::TwoD, PassId("test.mask"), pattern)
        .unwrap();
    passes
        .register_view_overlay(ViewDimension::TwoD, PassId("test.diagonal"), diagonal)
        .unwrap();
    passes
        .register_post_process(
            PassId("test.outline"),
            AFTER,
            SelectionOutline::from_frame_image(Color::rgb(0.0, 1.0, 0.0), mask.image()),
        )
        .unwrap();
    let lut = (0..8)
        .map(|index| {
            if index & 1 == 0 {
                [0, 0, 0, 255]
            } else {
                [79, 0, 158, 255]
            }
        })
        .collect::<Vec<_>>();
    world.entity_mut(camera).insert(ColorGradingSettings {
        lut: Some(ColorGradingLut::try_new(2, lut).unwrap()),
        ..Default::default()
    });
    #[cfg(feature = "shader-wesl")]
    let authored = {
        use nara_asset::{Assets, allocate_anonymous_handle};
        use nara_render_core::shader::{
            PostProcessShaderAsset, WeslSource, compile_post_process_wesl,
        };

        let wgsl = compile_post_process_wesl(
            WeslSource::new(
                "verify.post.wesl",
                r"
            @group(0) @binding(0) var source: texture_2d<f32>;
            @group(0) @binding(1) var linear_sampler: sampler;
            @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
                let rgba = textureLoad(source, vec2i(p.xy), 0);
                return rgba * vec4f(1.0, 1.0, 0.5, 1.0);
            }",
            ),
            |_, _| unreachable!(),
        )
        .unwrap();
        let handle = allocate_anonymous_handle().unwrap();
        world
            .entity_mut(camera)
            .insert(CustomPostProcess::new(handle, AFTER));
        world.init_resource::<Assets<PostProcessShaderAsset>>();
        let output = renderer.render_frame(&world, &batch, &[]).unwrap();
        let baseline = read(
            context.device(),
            context.queue(),
            output.images[1].1.native_texture().unwrap(),
            extent,
        );
        world
            .resource_mut::<Assets<PostProcessShaderAsset>>()
            .insert(handle, PostProcessShaderAsset::from_wgsl(wgsl).unwrap());
        baseline
    };
    let output = renderer.render_frame(&world, &batch, &[]).unwrap();
    let [(mask_packet, mask_output), (color_packet, color_output)] = output.images.as_slice()
    else {
        panic!("expected a mask image followed by its consumer");
    };
    assert_eq!((*mask_packet, *color_packet), (mask, consumer));
    let read_output = |output: &WgpuImageOutput| {
        read(
            context.device(),
            context.queue(),
            output.native_texture().unwrap(),
            extent,
        )
    };
    let mask_pixels = read_output(mask_output);
    for row in mask_pixels.as_chunks::<17>().0.iter() {
        assert_eq!(row[..8], [[0, 0, 0, 255]; 8]);
        assert_eq!(row[8..], [[255, 0, 0, 255]; 9]);
    }
    let pixels = read_output(color_output);
    let middle = &pixels[8 * 17..9 * 17];
    assert!(
        middle[7]
            .into_iter()
            .zip(middle[8])
            .all(|(left, right)| left.abs_diff(right) <= 2)
    );
    assert!(middle[8][1].abs_diff(225) <= 1 && middle[8][0] == 0 && middle[8][2] == 0);
    let graded_blue = if cfg!(feature = "shader-wesl") {
        80
    } else {
        112
    };
    assert!(middle[9][2].abs_diff(graded_blue) <= 3 && middle[9][0].abs_diff(56) <= 3);
    #[cfg(feature = "shader-wesl")]
    {
        let before = authored[8 * 17 + 9];
        assert!(before[2] >= middle[9][2] + 25);
        assert_eq!(before[0], middle[9][0]);
    }
    assert!(pixels[0][2] < middle[9][2] / 2);
    drop(output);
    for _ in 0..8 {
        let repeated = renderer.render_frame(&world, &batch, &[]).unwrap();
        assert_no_native_creates(repeated.report.work);
        assert_eq!(read_output(&repeated.images[0].1), mask_pixels);
        assert_eq!(read_output(&repeated.images[1].1), pixels);
    }

    renderer
        .passes_mut()
        .post_process_mut::<SelectionOutline>(PassId("test.outline"))
        .unwrap()
        .set_color(Color::rgb(1.0, 0.0, 0.0));
    let mut vignette = world.get_mut::<VignetteSettings>(camera).unwrap();
    vignette.smoothness = 0.0;
    vignette.roundness = 1.0;
    let changed = renderer.render_frame(&world, &batch, &[]).unwrap();
    assert_no_native_creates(changed.report.work);
    let changed_pixels = read_output(&changed.images[1].1);
    assert_eq!(changed_pixels[0], [0, 0, 0, 255]);
    assert!(changed_pixels[8 * 17 + 8][0].abs_diff(225) <= 1);
    assert!(changed_pixels[8 * 17 + 9][2] >= graded_blue - 3);
    drop(changed);

    world.get_mut::<FxaaSettings>(camera).unwrap().enabled = false;
    let without_fxaa = renderer.render_frame(&world, &batch, &[]).unwrap();
    let hard_edge = read_output(&without_fxaa.images[1].1);
    let edge = 10 * 17 + 5;
    assert_eq!(hard_edge[edge - 1][2], 0);
    assert!(changed_pixels[edge - 1][2] > 0);
    assert!(changed_pixels[edge][2] < hard_edge[edge][2]);
    assert_eq!(read_output(&without_fxaa.images[0].1), mask_pixels);
    drop(without_fxaa);

    let wrong_extent = RenderImagePacket::new(mask.image(), Extent2d::new(16, 17).unwrap())
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    assert!(matches!(
        renderer.render_frame(&world, &build(wrong_extent), &[]),
        Err(WgpuRenderError::InvalidTarget(
            "selection mask image extent differs from the world raster"
        ))
    ));
    renderer.check_errors().unwrap();
}

pub(super) fn test_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    fragment: &str,
) -> wgpu::RenderPipeline {
    let source = format!(
        r"
            @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {{
                let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
                return vec4f(positions[i], 0.0, 1.0);
            }}
            {fragment}"
    );
    fullscreen_test_pipeline(device, format, &source, ["vs", "fs"])
}

fn fullscreen_test_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    source: &str,
    [vertex, fragment]: [&str; 2],
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some(vertex),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some(fragment),
            compilation_options: Default::default(),
            targets: &[Some(format.into())],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

mod gpu_native {
    use super::*;
    use nara_render_core::gpu::{
        ChromaticAberrationSettings, FilmGrainSettings, LensDistortionSettings,
    };

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn uber_tail_single_pass_pixel_parity_and_barrier_fallback() {
        struct IdentityBarrier(Option<wgpu::RenderPipeline>);
        impl PostProcessPass for IdentityBarrier {
            fn record(
                &mut self,
                context: &mut RenderPassContext<'_>,
                pass: GraphPass<'_>,
            ) -> Result<(), WgpuRenderError> {
                let source = pass.read(0)?.target.view;
                let pipeline = self.0.get_or_insert_with(|| {
                    test_pipeline(
                        context.device,
                        context.target.format,
                        r"
                        @group(0) @binding(0) var source: texture_2d<f32>;
                        @fragment fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
                            return textureLoad(source, vec2i(p.xy), 0);
                        }",
                    )
                });
                let bg = context
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: None,
                        layout: &pipeline.get_bind_group_layout(0),
                        entries: &[wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(source),
                        }],
                    });
                let mut rp = context.begin_color_pass(
                    "test barrier",
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                );
                rp.set_pipeline(pipeline);
                rp.set_bind_group(0, &bg, &[]);
                rp.draw(0..3, 0..1);
                Ok(())
            }
        }

        let extent = Extent2d::new(16, 16).unwrap();
        let lut_a = {
            let mut l = ColorGradingLut::try_new(
                2,
                (0..8)
                    .map(|i| {
                        let c = |b| if i & b != 0 { 255 } else { 0 };
                        [c(1), c(2), c(4), 255]
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            l.domain = LutDomain::Linear;
            l
        };
        let lut_b = {
            let mut l = ColorGradingLut::try_new(
                2,
                (0..8)
                    .map(|i| {
                        let c = |b| if i & b != 0 { 200 } else { 40 };
                        [c(1), c(2), c(4), 255]
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            l.domain = LutDomain::Linear;
            l
        };
        let mut world = World::new();
        let camera = world
            .spawn((
                HdrSettings::pbr_neutral(),
                ColorGradingSettings {
                    hue_shift: 35.0,
                    lift: glam::Vec3::new(0.05, 0.0, 0.02),
                    gamma: glam::Vec3::new(1.1, 0.95, 1.05),
                    gain: glam::Vec3::new(1.1, 1.0, 0.9),
                    lut: Some(lut_a),
                    secondary_lut: Some(lut_b),
                    lut_blend: 0.5,
                    ..Default::default()
                },
                VignetteSettings {
                    intensity: 0.4,
                    smoothness: 0.6,
                    ..Default::default()
                },
                FilmGrainSettings {
                    intensity: 0.2,
                    response: 0.5,
                    grain_size: 1.0,
                    animated: false,
                    ..Default::default()
                },
                ScreenFadeSettings {
                    enabled: true,
                    color: Color::BLACK,
                    alpha: 0.1,
                },
            ))
            .id();
        let packet = window_camera_packet(extent, None, Color::rgb(0.9, 0.35, 0.15), camera);
        let input = linear_capture(&world, packet);

        // Path 1: Fused 1-pass Uber-Tail (stock order).
        let mut fused_renderer = gpu();
        let fused_target =
            ReadbackTarget::new(&fused_renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let (fused_pixels, cold) =
            fused_target.draw_with_world(&mut fused_renderer, &world, &input);
        let passes = cold.pass_ids(input.packet().target());
        assert!(passes.contains(&PassId("nara.composite")));
        assert!(!passes.contains(&PassId("nara.color_grading")));
        assert!(!passes.contains(&PassId("nara.post.vignette")));
        assert!(!passes.contains(&PassId("nara.post.fade")));
        assert!(!passes.contains(&PassId("nara.post.output")));
        // Steady-state zero allocations, zero post-process bind group creates & zero LUT re-uploads.
        for _ in 0..4 {
            let (steady, report) =
                fused_target.draw_with_world(&mut fused_renderer, &world, &input);
            assert_eq!(steady, fused_pixels);
            assert_no_native_creates(report.work);
            assert_eq!(report.work.created_post_process_bind_group_calls, 0);
            assert_eq!(report.work.issued_texture_write_calls, 0);
        }

        // Path 2: Standalone ColorGrading behind a fusion barrier must match within <= 1 LSB.
        let mut barrier_renderer = Renderer::new(fused_renderer.context().clone());
        barrier_renderer
            .passes_mut()
            .register_post_process(PassId("test.barrier"), AFTER, IdentityBarrier(None))
            .unwrap();
        register_stock_post_process(barrier_renderer.passes_mut());
        let barrier_target =
            ReadbackTarget::new(&barrier_renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let (barrier_pixels, barrier_report) =
            barrier_target.draw_with_world(&mut barrier_renderer, &world, &input);
        let barrier_passes = barrier_report.pass_ids(input.packet().target());
        assert!(barrier_passes.contains(&PassId("nara.color_grading")));
        assert!(barrier_passes.contains(&PassId("nara.post.finish")));
        assert!(!barrier_passes.contains(&PassId("nara.post.fade")));
        for (i, (a, b)) in fused_pixels.iter().zip(&barrier_pixels).enumerate() {
            for c in 0..4 {
                assert!(
                    a[c].abs_diff(b[c]) <= 1,
                    "pixel {i} channel {c}: fused={a:?} vs standalone={b:?}"
                );
            }
        }
        fused_renderer.check_errors().unwrap();
        barrier_renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn pbr_neutral_preserves_midtone_hue_and_compresses_hdr_highlights() {
        let extent = Extent2d::new(1, 1).unwrap();
        let mut world = World::new();
        let mut renderer = gpu();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let camera = world.spawn(HdrSettings::pbr_neutral()).id();
        let draw_color = |renderer: &mut Renderer, world: &World, color: Color| {
            let packet = window_camera_packet(extent, None, color, camera);
            target
                .draw_with_world(renderer, world, &linear_capture(world, packet))
                .0[0]
        };

        // Transparent stays exact zero.
        assert_eq!(
            draw_color(&mut renderer, &world, Color::rgba(4.0, 2.0, 1.0, 0.0)),
            [0, 0, 0, 0]
        );
        // Midtone below 0.76: offset = 0.04 (since min=0.1 >= 0.08) -> (0.46, 0.16, 0.06).
        let mid = draw_color(&mut renderer, &world, Color::rgb(0.5, 0.2, 0.1));
        for (got, want) in mid.into_iter().zip([117u8, 41, 15, 255]) {
            assert!(got.abs_diff(want) <= 1, "midtone {mid:?} vs {want}");
        }
        // Bright HDR highlight compresses smoothly into (0, 255) and preserves half coverage.
        let opaque = draw_color(&mut renderer, &world, Color::rgba(8.0, 2.0, 1.0, 1.0));
        let half = draw_color(&mut renderer, &world, Color::rgba(8.0, 2.0, 1.0, 0.5));
        assert_eq!(opaque[3], 255);
        assert!(half[3].abs_diff(128) <= 1);
        assert!(opaque[0] > opaque[1] && opaque[1] > opaque[2]);
        for c in 0..3 {
            assert!((1..255).contains(&opaque[c]), "{opaque:?}");
            assert!(half[c].abs_diff(opaque[c].div_ceil(2)) <= 1);
        }
        // Distinct from ACES and AgX.
        world.entity_mut(camera).insert(HdrSettings::aces());
        let aces = draw_color(&mut renderer, &world, Color::rgb(8.0, 2.0, 1.0));
        world.entity_mut(camera).insert(HdrSettings::agx());
        let agx = draw_color(&mut renderer, &world, Color::rgb(8.0, 2.0, 1.0));
        assert_ne!(opaque, aces);
        assert_ne!(opaque, agx);
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn hue_shift_lgg_and_dual_lut_grade_pixels_with_zero_steady_alloc() {
        let extent = Extent2d::new(4, 4).unwrap();
        let mut world = World::new();
        let mut renderer = gpu();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let camera = world.spawn_empty().id();
        let draw = |renderer: &mut Renderer, world: &World, color: Color| {
            let packet = window_camera_packet(extent, None, color, camera);
            target.draw_with_world(renderer, world, &linear_capture(world, packet))
        };

        // +120 deg hue shift rotates pure red -> pure green.
        world.entity_mut(camera).insert(ColorGradingSettings {
            hue_shift: 120.0,
            ..Default::default()
        });
        let (shifted, _) = draw(&mut renderer, &world, Color::rgb(1.0, 0.0, 0.0));
        assert!(shifted[0][0] <= 2 && shifted[0][1] >= 253 && shifted[0][2] <= 2);

        // Lift brightens black, gamma=2.0 brightens 0.25 -> 0.5, gain scales channels.
        world.entity_mut(camera).insert(ColorGradingSettings {
            lift: glam::Vec3::new(0.2, 0.0, 0.0),
            ..Default::default()
        });
        let (lifted, _) = draw(&mut renderer, &world, Color::BLACK);
        assert!(lifted[0][0].abs_diff(51) <= 1 && lifted[0][1] == 0 && lifted[0][2] == 0);

        world.entity_mut(camera).insert(ColorGradingSettings {
            gamma: glam::Vec3::splat(2.0),
            ..Default::default()
        });
        let (gamma_mid, _) = draw(&mut renderer, &world, Color::rgb(0.25, 0.25, 0.25));
        assert!(gamma_mid[0][0].abs_diff(128) <= 1);

        world.entity_mut(camera).insert(ColorGradingSettings {
            gain: glam::Vec3::new(0.5, 2.0, 1.0),
            ..Default::default()
        });
        let (gained, _) = draw(&mut renderer, &world, Color::rgb(0.4, 0.4, 0.4));
        assert!(gained[0][0].abs_diff(51) <= 1);
        assert!(gained[0][1].abs_diff(204) <= 1);
        assert!(gained[0][2].abs_diff(102) <= 1);

        // Dual 3D LUT steady zero allocations & zero writes.
        let mut lut_a = ColorGradingLut::try_new(2, [[200, 0, 0, 255]; 8]).unwrap();
        lut_a.domain = LutDomain::Linear;
        let mut lut_b = ColorGradingLut::try_new(2, [[0, 200, 0, 255]; 8]).unwrap();
        lut_b.domain = LutDomain::Linear;
        world
            .entity_mut(camera)
            .insert(ColorGradingSettings::with_lut_blend(lut_a, lut_b, 0.5));
        let (first, cold) = draw(&mut renderer, &world, Color::WHITE);
        assert_eq!(cold.work.issued_texture_write_calls, 2);
        assert!(first[0][0].abs_diff(100) <= 2 && first[0][1].abs_diff(100) <= 2);
        for _ in 0..4 {
            let (steady, report) = draw(&mut renderer, &world, Color::WHITE);
            assert_eq!(steady, first);
            assert_no_native_creates(report.work);
            assert_eq!(report.work.created_post_process_bind_group_calls, 0);
            assert_eq!(report.work.issued_texture_write_calls, 0);
        }
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn lens_distortion_isolates_split_screen_and_zeroes_out_of_bounds() {
        let extent = Extent2d::new(32, 16).unwrap();
        let left = ViewportRect::new(0, 0, 16, 16).unwrap();
        let right = ViewportRect::new(16, 0, 16, 16).unwrap();
        let mut world = World::new();
        let left_cam = world
            .spawn(LensDistortionSettings {
                enabled: true,
                intensity: 0.9,
                ..Default::default()
            })
            .id();
        let right_cam = world.spawn_empty().id();
        let packet = viewport_packet(
            extent,
            None,
            [
                (left_cam, left, ViewLoadOp::ClearViewport(Color::RED)),
                (right_cam, right, ViewLoadOp::ClearViewport(Color::GREEN)),
            ],
        );
        let input = linear_capture(&world, packet.clone());
        let mut renderer = gpu();
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let (pixels, _) = target.draw_with_world(&mut renderer, &world, &input);
        let at = |pixels: &[[u8; 4]], x: u32, y: u32| pixels[(y * extent.width + x) as usize];

        // Corner of left view warps outside [0, 1] -> transparent black.
        assert_eq!(at(&pixels, 0, 0), [0, 0, 0, 0]);
        // Center of left view remains pure red with zero green bleed from right view.
        assert_eq!(at(&pixels, 8, 8), [255, 0, 0, 255]);
        // Left side of split seam (x=15) never pulls green from right view (x=16).
        for y in 0..extent.height {
            assert_eq!(
                at(&pixels, 15, y)[1],
                0,
                "green leaked into left view at y={y}"
            );
            assert_eq!(
                at(&pixels, 16, y),
                [0, 255, 0, 255],
                "right view altered at y={y}"
            );
        }

        // Right split-screen viewport (view_rect.xy = (16, 0)): barrel and scaled pincushion
        // must both isolate strictly to the right half without pulling red across x=16.
        world
            .entity_mut(left_cam)
            .remove::<LensDistortionSettings>();
        for lens in [
            LensDistortionSettings {
                enabled: true,
                intensity: 0.9,
                ..Default::default()
            },
            LensDistortionSettings {
                enabled: true,
                intensity: -1.0,
                scale: 0.5,
                ..Default::default()
            },
        ] {
            world.entity_mut(right_cam).insert(lens);
            let right_input = linear_capture(&world, packet.clone());
            let (right_pixels, _) = target.draw_with_world(&mut renderer, &world, &right_input);
            assert_eq!(at(&right_pixels, 16, 0), [0, 0, 0, 0], "{lens:?}");
            assert_eq!(at(&right_pixels, 31, 15), [0, 0, 0, 0], "{lens:?}");
            assert_eq!(at(&right_pixels, 24, 8), [0, 255, 0, 255], "{lens:?}");
            for y in 0..extent.height {
                assert_eq!(
                    at(&right_pixels, 15, y),
                    [255, 0, 0, 255],
                    "left view altered at y={y} for {lens:?}"
                );
                assert_eq!(
                    at(&right_pixels, 16, y)[0],
                    0,
                    "red leaked into right view at y={y} for {lens:?}"
                );
            }
        }
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn chromatic_aberration_shifts_rb_keeps_sharp_center_and_honors_deadzone() {
        let extent = Extent2d::new(64, 16).unwrap();
        let mut world = World::new();
        let camera = world
            .spawn((
                SharpenSettings {
                    enabled: true,
                    sharpen_strength: 0.75,
                },
                ChromaticAberrationSettings {
                    enabled: true,
                    intensity: 1.0,
                    start_offset: 0.3,
                },
            ))
            .id();
        let mut renderer = gpu();
        renderer
            .passes_mut()
            .register_view_overlay(
                ViewDimension::TwoD,
                PassId("test.ca_bars"),
                TestPattern::new(
                    r"
                    @fragment fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
                        if p.y < 4.0 {
                            // Top strip has transparent right edge wide enough that tap_r at x=55
                            // lands past texel 56.5 and truly hits the alpha==0 fallback.
                            let a = select(1.0, 0.0, p.x >= 56.0);
                            return vec4f(vec3f(0.8 * a), a);
                        }
                        let bar = (p.x >= 31.0 && p.x < 33.0) || (p.x >= 54.0 && p.x < 58.0);
                        return vec4f(vec3f(select(0.0, 1.0, bar)), 1.0);
                    }",
                ),
            )
            .unwrap();
        let packet = window_camera_packet(extent, None, Color::BLACK, camera);
        let input = linear_capture(&world, packet);
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let (pixels, _) = target.draw_with_world(&mut renderer, &world, &input);
        let at = |x: u32, y: u32| pixels[(y * extent.width + x) as usize];

        // Inside dead-zone (center bar): zero R/B separation.
        let center = at(32, 8);
        assert_eq!(center[0], center[1]);
        assert_eq!(center[1], center[2]);
        assert_eq!(center[0], 255);

        // Near right edge bar (x=54..58): R and B diverge horizontally while G stays on the bar.
        let left_fringe = at(53, 8);
        let right_fringe = at(58, 8);
        assert!(
            left_fringe[0] > left_fringe[2],
            "expected red shift {left_fringe:?}"
        );
        assert!(
            right_fringe[2] > right_fringe[0],
            "expected blue shift {right_fringe:?}"
        );

        // Alpha==0 fallback: pixel at (55, 1) taps >1.3 px right into transparent [56..64),
        // hitting tap_r.a == 0.0 and preserving center.r (~204) instead of darkening to 0.
        let alpha_edge = at(55, 1);
        assert!(
            alpha_edge[0].abs_diff(204) <= 1 && alpha_edge[3] == 255,
            "{alpha_edge:?}"
        );
        assert_eq!(at(56, 1), [0, 0, 0, 0]);
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn film_grain_supports_static_vs_animated_and_preserves_zero_alpha() {
        let extent = Extent2d::new(16, 16).unwrap();
        let mut world = World::new();
        let camera = world
            .spawn(FilmGrainSettings {
                enabled: true,
                intensity: 0.8,
                response: 0.5,
                grain_size: 1.0,
                animated: false,
            })
            .id();
        let mut renderer = gpu();
        renderer
            .passes_mut()
            .register_view_overlay(
                ViewDimension::TwoD,
                PassId("test.grain_half"),
                TestPattern::new(
                    r"
                    @fragment fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
                        if p.x < 8.0 {
                            return vec4f(0.0);
                        }
                        return vec4f(0.5, 0.5, 0.5, 1.0);
                    }",
                ),
            )
            .unwrap();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let template = window_camera_packet(extent, None, Color::TRANSPARENT, camera);
        let window = Window::new("grain", WindowResolution::new(extent.width, extent.height));
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            target: RenderTarget::Window(window.id),
            ..template.views()[0]
        });
        let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
        let draw_frame = |renderer: &mut Renderer, world: &World, frame_index: u64| {
            let mut builder = RenderFrameBuilder::new(source, frame_index, &views);
            builder.add_window(&window, false);
            let packet = builder.build().unwrap().packets()[0].clone();
            target
                .draw_with_world(renderer, world, &linear_capture(world, packet))
                .0
        };

        // Static grain: visible variation on opaque side, identical across frames, exact zero on alpha==0.
        let static_1 = draw_frame(&mut renderer, &world, 1);
        let static_2 = draw_frame(&mut renderer, &world, 2);
        assert_eq!(static_1, static_2);
        let mut opaque_values = std::collections::HashSet::new();
        for y in 0..extent.height {
            for x in 0..extent.width {
                let px = static_1[(y * extent.width + x) as usize];
                if x < 8 {
                    assert_eq!(px, [0, 0, 0, 0], "alpha==0 polluted at ({x},{y}): {px:?}");
                } else {
                    opaque_values.insert(px[0]);
                }
            }
        }
        assert!(opaque_values.len() > 4, "expected visible grain variance");

        // Animated grain: varies across frame indices while still preserving exact alpha==0.
        world.get_mut::<FilmGrainSettings>(camera).unwrap().animated = true;
        let anim_1 = draw_frame(&mut renderer, &world, 1);
        let anim_2 = draw_frame(&mut renderer, &world, 2);
        assert_ne!(anim_1, anim_2);
        for y in 0..extent.height {
            for x in 0..8 {
                let i = (y * extent.width + x) as usize;
                assert_eq!(anim_1[i], [0, 0, 0, 0]);
                assert_eq!(anim_2[i], [0, 0, 0, 0]);
            }
        }
        renderer.check_errors().unwrap();
    }
}
