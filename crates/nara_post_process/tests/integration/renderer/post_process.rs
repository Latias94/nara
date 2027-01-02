use nara_render_core::gpu::{
    BloomSettings, RenderViewPass, ScreenFadeSettings, SharpenSettings, VignetteSettings,
    premultiplied_clear_color,
};

use super::*;

mod after_bloom;
mod chain;
#[cfg(feature = "shader-reflect")]
mod fullscreen_material;
#[cfg(feature = "shader-wesl")]
mod scene_inputs;
mod view_scope;

#[test]
fn fusion_snapshots_both_luts_and_preserves_fxaa_as_a_barrier() {
    use nara_post_process::{ColorGrading, Fxaa};
    use nara_render_core::gpu::{
        ColorGradingLut, ColorGradingSettings, CompositeParameters, PostProcessInvocation,
        PostProcessPass,
    };
    let lut = |value| ColorGradingLut::try_new(2, [[value, 0, 0, 255]; 8]).unwrap();
    let mut world = World::new();
    let camera = world
        .spawn(ColorGradingSettings::with_lut_blend(lut(32), lut(64), 0.0))
        .id();
    let packet = window_camera_packet(Extent2d::new(8, 8).unwrap(), None, Color::BLACK, camera);
    let invocation = PostProcessInvocation {
        view: Some(&packet.views()[0]),
        index: 0,
    };
    let parameters = ColorGrading::default().composite_parameters(&world, &packet, invocation);
    let Some(CompositeParameters::ColorGrading(snapshot)) = parameters else {
        panic!()
    };
    world.entity_mut(camera).remove::<ColorGradingSettings>();
    assert_eq!(snapshot.settings.lut_blend, 0.0);
    let [Some(first), Some(second)] = &snapshot.images else {
        panic!()
    };
    assert_ne!(first.content_hash(), second.content_hash());
    assert!(
        Fxaa::default()
            .composite_parameters(&world, &packet, invocation)
            .is_none()
    );
}

#[test]
fn post_process_presets_select_tone_mapping_and_default_effects() {
    use nara_render_core::prelude::{BloomMode, HdrSettings, ToneMapping};

    assert_eq!(HdrSettings::default().tone_mapping, ToneMapping::Auto);
    assert_eq!(HdrSettings::linear().tone_mapping, ToneMapping::None);
    for (hdr, tone_mapping) in [
        (HdrSettings::agx(), ToneMapping::AgX),
        (HdrSettings::aces(), ToneMapping::Aces),
        (HdrSettings::pbr_neutral(), ToneMapping::PbrNeutral),
    ] {
        assert_eq!(hdr.tone_mapping, tone_mapping);
    }
    assert_eq!(BloomSettings::default().mode, BloomMode::MipChain);
    assert_eq!(SharpenSettings::default().sharpen_strength, 0.0);
}

fn vulkan_renderer() -> Renderer {
    let context = crate::gpu::shared_gpu(Some(if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    }));
    assert_eq!(
        context.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let mut renderer = Renderer::new(context);
    register_stock_post_process(renderer.passes_mut());
    renderer
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn camera_components_toggle_stock_passes_and_grade_pixels() {
    use nara_render_core::prelude::{ColorGradingSettings, FxaaSettings};

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::rgb(0.25, 0.0, 0.0), camera);
    let target_id = packet.target();
    let mut renderer = vulkan_renderer();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let draw = |renderer: &mut Renderer, world: &World| {
        target.draw_with_world(
            renderer,
            world,
            &RenderInput::capture(world, packet.clone()),
        )
    };
    let (baseline, _) = draw(&mut renderer, &world);
    world.entity_mut(camera).insert(FxaaSettings::default());
    world.entity_mut(camera).insert(ColorGradingSettings {
        saturation: 0.0,
        ..Default::default()
    });
    let (graded, report) = draw(&mut renderer, &world);
    assert!(
        report
            .pass_ids(target_id)
            .contains(&PassId("nara.composite"))
    );
    assert!(
        !report
            .pass_ids(target_id)
            .contains(&PassId("nara.color_grading"))
    );
    assert!(report.pass_ids(target_id).contains(&PassId("nara.fxaa")));
    assert!(baseline[0][0] > baseline[0][1]);
    assert_eq!(graded[0][0], graded[0][1]);
    assert_eq!(graded[0][1], graded[0][2]);
    assert!(graded[0][0] > 0);

    world
        .get_mut::<ColorGradingSettings>(camera)
        .unwrap()
        .enabled = false;
    world.get_mut::<FxaaSettings>(camera).unwrap().enabled = false;
    let (disabled, report) = draw(&mut renderer, &world);
    assert!(
        !report
            .pass_ids(target_id)
            .contains(&PassId("nara.color_grading"))
    );
    assert!(!report.pass_ids(target_id).contains(&PassId("nara.fxaa")));
    assert_eq!(disabled, baseline);
}

fn max_lsb_outside(
    extent: Extent2d,
    viewport: ViewportRect,
    baseline: &[[u8; 4]],
    processed: &[[u8; 4]],
) -> u8 {
    baseline
        .iter()
        .zip(processed)
        .enumerate()
        .filter(|(index, _)| {
            let x = *index as u32 % extent.width;
            let y = *index as u32 / extent.width;
            x < viewport.physical_x
                || x >= viewport.physical_x + viewport.physical_width
                || y < viewport.physical_y
                || y >= viewport.physical_y + viewport.physical_height
        })
        .flat_map(|(_, (baseline, processed))| {
            baseline.iter().zip(processed).map(|(a, b)| a.abs_diff(*b))
        })
        .max()
        .unwrap()
}

fn write_readback_proof(name: &str, extent: Extent2d, panels: &[&[[u8; 4]]]) {
    let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") else {
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    std::fs::create_dir_all(&directory).unwrap();
    let zoom = 3;
    let width = (extent.width as usize * panels.len() + panels.len() - 1) * zoom;
    let height = extent.height as usize * zoom;
    let mut pixels = Vec::with_capacity(width * height);
    let mut row = Vec::with_capacity(width);
    for y in 0..extent.height as usize {
        row.clear();
        let start = y * extent.width as usize;
        for (index, panel) in panels.iter().enumerate() {
            if index > 0 {
                row.extend(std::iter::repeat_n([96, 96, 96, 255], zoom));
            }
            for &pixel in &panel[start..start + extent.width as usize] {
                row.extend(std::iter::repeat_n(pixel, zoom));
            }
        }
        for _ in 0..zoom {
            pixels.extend_from_slice(&row);
        }
    }
    let path = directory.join(name);
    crate::write_rgba8_png(
        &path,
        width as u32,
        height as u32,
        bytemuck::cast_slice(&pixels),
    );
    println!("Readback proof written to {}", path.display());
}

fn viewport_packet(
    extent: Extent2d,
    canvas: Option<WorldCanvas>,
    world_views: impl IntoIterator<Item = (Entity, ViewportRect, ViewLoadOp)>,
) -> RenderFramePacket {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let window = Window::new(
        "post process",
        WindowResolution::new(extent.width, extent.height),
    );
    let mut views = ExtractedViews::default();
    for (order, (camera_entity, viewport, load)) in world_views.into_iter().enumerate() {
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            target: RenderTarget::Window(window.id),
            order: order as i32,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load,
        });
    }
    let packet = build_render_frame_packet_with_world_canvas(
        runtime.generation(),
        1,
        Some(window.id),
        [&window],
        &views,
        canvas,
    )
    .unwrap()
    .unwrap();
    runtime.finish().unwrap();
    packet
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn post_process_pixels_and_steady_state_allocations() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::rgba(0.125, 0.125, 0.125, 0.5), camera);
    let absent = linear_capture(&world, packet.clone());
    let bloom = BloomSettings {
        enabled: true,
        soft_knee: 0.0,
        mode: BloomMode::Classic,
        threshold: 1.0,
        intensity: 4.0,
        radius: 8.0,
    };
    world.entity_mut(camera).insert((
        BloomSettings {
            intensity: 0.0,
            ..bloom
        },
        VignetteSettings {
            intensity: 0.0,
            ..Default::default()
        },
        ScreenFadeSettings {
            enabled: true,
            color: Color::WHITE,
            alpha: 0.0,
        },
    ));
    let zero = linear_capture(&world, packet.clone());
    world.entity_mut(camera).insert(bloom);
    let active = linear_capture(&world, packet.clone());
    world.entity_mut(camera).insert(BloomSettings {
        radius: 0.0,
        ..bloom
    });
    let local = linear_capture(&world, packet.clone());
    world.entity_mut(camera).insert(BloomSettings {
        intensity: 0.0002,
        ..bloom
    });
    let bounded_hdr = linear_capture(&world, packet.clone());
    let overflowing_hdr = linear_capture(&world, packet);

    let mut renderer = gpu();
    let highlight = install_highlight(&mut renderer, Color::rgb(4.0, 0.125, 0.125));
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let (baseline, cold_direct) = target.draw(&mut renderer, &absent);
    let (zero_pixels, warm_direct) = target.draw(&mut renderer, &zero);
    assert_eq!(zero_pixels, baseline);
    assert_no_native_creates(warm_direct.work);
    assert_eq!(
        warm_direct.work.issued_buffer_write_calls,
        cold_direct.work.issued_buffer_write_calls,
    );
    assert_eq!(renderer.texture_cache_stats(), TextureCacheStats::default());
    assert_eq!(baseline[8 * 17 + 8][0], 255);

    let (blurred, cold) = target.draw(&mut renderer, &active);
    assert_eq!(cold.work.created_texture_calls, 3);
    let (unblurred, warm) = target.draw(&mut renderer, &local);
    assert_no_native_creates(warm.work);
    for index in [8 * 17 + 4, 4 * 17 + 8] {
        assert_eq!(unblurred[index], baseline[index]);
        assert!(blurred[index][0] > baseline[index][0] + 8);
        assert_eq!(blurred[index][3], baseline[index][3]);
    }
    for _ in 0..3 {
        let (pixels, report) = target.draw(&mut renderer, &active);
        assert_eq!(pixels, blurred);
        assert_no_native_creates(report.work);
    }
    let cache = renderer.texture_cache_stats();
    let (disabled_again, report) = target.draw(&mut renderer, &zero);
    assert_eq!(disabled_again, baseline);
    assert_eq!(renderer.texture_cache_stats(), cache);
    assert_no_native_creates(report.work);

    highlight.set(Color::rgb(65_504.0, 20_000.0, 0.125));
    let (bounded, _) = target.draw(&mut renderer, &bounded_hdr);
    highlight.set(Color::rgb(100_000.0, 20_000.0, 0.125));
    let (overflowing, _) = target.draw(&mut renderer, &overflowing_hdr);
    for index in [8 * 17 + 4, 4 * 17 + 8] {
        assert!(bounded[index][0] > baseline[index][0] + 8);
        assert_eq!(overflowing[index], bounded[index]);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hdr_tone_mapping_uses_straight_color_and_preserves_coverage() {
    let extent = Extent2d::new(1, 1).unwrap();
    let mut world = World::new();
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let camera = world.spawn_empty().id();
    let [aces, agx] = [ToneMapping::Aces, ToneMapping::AgX].map(|tone_mapping| {
        world
            .entity_mut(camera)
            .insert(HdrSettings { tone_mapping });
        let [opaque, translucent, transparent] = [1.0, 0.5, 0.0].map(|alpha| {
            let packet =
                window_camera_packet(extent, None, Color::rgba(2.0, 2.0, 2.0, alpha), camera);
            let input = linear_capture(&world, packet);
            target.draw(&mut renderer, &input).0[0]
        });
        assert_eq!(opaque[3], 255);
        assert!(translucent[3].abs_diff(128) <= 1);
        assert_eq!(transparent, [0; 4]);
        for channel in 0..3 {
            assert!((1..255).contains(&opaque[channel]));
            let half_coverage = opaque[channel].div_ceil(2);
            assert!(translucent[channel].abs_diff(half_coverage) <= 1);
        }
        opaque
    });
    assert_ne!(aces, agx);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mip_bloom_spreads_light_and_reuses_its_single_scratch_texture() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::rgba(0.125, 0.125, 0.125, 0.5), camera);
    let without_bloom = RenderInput::capture(&world, packet.clone());
    let [local, wide] = [0.0, 16.0].map(|radius| {
        world.entity_mut(camera).insert(BloomSettings {
            enabled: true,
            soft_knee: 0.0,
            mode: BloomMode::MipChain,
            threshold: 1.0,
            intensity: 1.0,
            radius,
        });
        RenderInput::capture(&world, packet.clone())
    });

    let mut renderer = gpu();
    install_highlight(&mut renderer, Color::rgb(256.0, 0.125, 0.125));
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    target.draw(&mut renderer, &without_bloom);
    let (local, cold) = target.draw(&mut renderer, &local);
    assert_eq!(cold.work.created_texture_calls, 2);
    let (spread, warm) = target.draw(&mut renderer, &wide);
    assert_no_native_creates(warm.work);
    for index in [8 * 17 + 3, 3 * 17 + 8] {
        assert!(spread[index][0] > local[index][0]);
        assert_eq!(spread[index][1..], local[index][1..]);
    }
    let (repeated, warm) = target.draw(&mut renderer, &wide);
    assert_eq!(spread, repeated);
    assert_no_native_creates(warm.work);
}

fn install_highlight(renderer: &mut Renderer, color: Color) -> std::rc::Rc<std::cell::Cell<Color>> {
    use std::{cell::Cell, rc::Rc};

    struct Highlight(Rc<Cell<Color>>);
    impl RenderViewPass for Highlight {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let previous = graph.scene_color();
            let color = graph.next_version(previous);
            let input = matches!(view.load, ViewLoadOp::Load).then_some(previous);
            graph.add_pass(
                PassId("test.highlight"),
                nara_render_core::gpu::ViewStepId::new("main"),
                input.as_slice(),
                &[color],
            );
            graph.set_scene_color(color);
            Ok(())
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            _: nara_render_core::gpu::ViewStepId,
            _: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            let color = self.0.get();
            let shader = context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("post process highlight"),
                    source: wgpu::ShaderSource::Wgsl(
                        format!(
                            r#"
                    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {{
                        let pos = array(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
                        return vec4(pos[i], 0.0, 1.0);
                    }}
                    @fragment fn fs() -> @location(0) vec4<f32> {{
                        let rgb = min(vec3<f32>({:?}, {:?}, {:?}), vec3(65504.0));
                        return vec4(rgb, 1.0);
                    }}"#,
                            color.r, color.g, color.b
                        )
                        .into(),
                    ),
                });
            let pipeline = context
                .device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: None,
                    layout: None,
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs"),
                        compilation_options: Default::default(),
                        targets: &[Some(context.target.format.into())],
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                });
            let load = match view.load {
                ViewLoadOp::Load | ViewLoadOp::ClearViewport(_) => wgpu::LoadOp::Load,
                ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            };
            let (x, y) = (
                context.target.extent.width / 2,
                context.target.extent.height / 2,
            );
            let mut pass = context.begin_color_pass("test highlight", load);
            pass.set_scissor_rect(x, y, 1, 1);
            pass.set_pipeline(&pipeline);
            pass.draw(0..3, 0..1);
            Ok(())
        }
    }
    let color = Rc::new(Cell::new(color));
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_2D,
            Highlight(Rc::clone(&color)),
        )
        .unwrap();
    color
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn vignette_transition_reaches_the_corners() {
    let extent = Extent2d::new(17, 17).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::rgba(1.0, 1.0, 1.0, 0.5), camera);
    world.entity_mut(camera).insert(VignetteSettings {
        intensity: 1.0,
        smoothness: 0.5,
        ..Default::default()
    });
    let input = linear_capture(&world, packet);
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let (pixels, _) = target.draw(&mut renderer, &input);
    let corner = pixels[0];
    let near_corner = pixels[17 + 1];
    assert!(corner[0] > 0 && corner[0] < near_corner[0]);
    assert!(near_corner[0].abs_diff(36) <= 1);
    assert!(
        pixels[8 * 17 + 8]
            .into_iter()
            .all(|channel| channel.abs_diff(128) <= 1)
    );
    assert_eq!(corner, pixels[17 * 17 - 1]);
    assert!(corner[3].abs_diff(128) <= 1);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn vignette_bounds_hdr_before_attenuating_it() {
    let extent = Extent2d::new(512, 512).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.entity_mut(camera).insert(VignetteSettings {
        intensity: 1.0,
        smoothness: 1.0,
        ..Default::default()
    });
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let [bounded, overflowing] = [65_504.0, f32::INFINITY].map(|red| {
        let packet = window_camera_packet(extent, None, Color::rgb(red, 0.0, 0.0), camera);
        target
            .draw(&mut renderer, &RenderInput::capture(&world, packet))
            .0[0]
    });
    assert!((1..255).contains(&bounded[0]), "{bounded:?}");
    assert_eq!(overflowing, bounded);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn post_process_preserves_canvas_and_leased_image_targets() {
    const MAX_ACTIVE_TEXTURES: usize = 8;

    let mut renderer = Renderer::new(crate::gpu::isolated_gpu(None, Default::default()));
    let context = renderer.context().clone();
    let mut world = World::new();
    world.insert_resource(nara_render_core::gpu::RenderMemoryBudget {
        max_active_textures: Some(MAX_ACTIVE_TEXTURES),
        ..Default::default()
    });
    let camera = world
        .spawn((
            VignetteSettings {
                intensity: 1.0,
                ..Default::default()
            },
            ScreenFadeSettings {
                enabled: true,
                color: Color::rgba(0.0, 1.0, 0.0, 0.5),
                alpha: 0.5,
            },
        ))
        .id();
    let (window, image, extent) = frame_for_camera(true, camera);
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Bgra8UnormSrgb);
    let window = RenderInput::capture(&world, window.packet().clone());
    let effects = RenderInput::capture(&world, image.packet().clone());
    let (pixels, cold) = target.draw(&mut renderer, &window);
    assert_eq!(cold.work.created_texture_calls, 1);
    assert_eq!(pixels[0], [0, 0, 255, 255]);
    let interior = pixels[2 * 8 + 2];
    for index in [2 * 8 + 3, 3 * 8 + 2, 3 * 8 + 3] {
        assert_eq!(pixels[index], interior);
    }
    assert!(interior[0].abs_diff(120) <= 1);
    assert!(interior[1].abs_diff(137) <= 1);
    assert_eq!(interior[2..], [0, 112]);
    let edge = pixels[2 * 8];
    assert!(edge[0] < interior[0]);
    assert_eq!(edge[1..], interior[1..]);

    let (output, report) = renderer.render_to_image(&World::new(), &effects).unwrap();
    assert_eq!(report.work.created_texture_calls, 1);
    assert_eq!(report.work.created_buffer_calls, 0);
    assert_eq!(renderer.texture_cache_stats().idle, 0);
    let read_output = |output: &WgpuImageOutput| {
        read(
            context.device(),
            context.queue(),
            output.native_texture().unwrap(),
            extent,
        )
    };
    assert_eq!(read_output(&output), pixels);
    renderer.poll_gpu().unwrap();
    assert_eq!(renderer.texture_cache_stats().idle, 1);

    let plain = frame(false).1;
    let mut held = Vec::new();
    for _ in 0..MAX_ACTIVE_TEXTURES - 2 {
        held.push(renderer.render_to_image(&world, &plain).unwrap().0);
    }
    wait(context.device(), None);
    renderer.poll_gpu().unwrap();
    let cache = renderer.texture_cache_stats();
    assert!(matches!(
        renderer.render_to_image(&world, &effects),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(renderer.texture_cache_stats(), cache);
    drop(held.pop());
    let (reused, report) = renderer.render_to_image(&world, &effects).unwrap();
    assert_no_native_creates(report.work);
    assert_ne!(reused.native_texture(), output.native_texture());
    assert_eq!(read_output(&reused), pixels);
    assert_eq!(read_output(&output), pixels);

    context.device().destroy();
    assert!(matches!(
        renderer.check_errors(),
        Err(WgpuRenderError::DeviceLost)
    ));
    assert!(output.native_texture().is_none());
    assert!(reused.native_texture().is_none());
}

// UNORM window attachments receive an sRGB presentation pass. Capture the
// same views into a linear offscreen attachment for linear pixel assertions.
fn linear_capture(world: &World, packet: RenderFramePacket) -> RenderInput {
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        packet.target().extent(),
    )
    .unwrap();
    RenderInput::capture(world, packet.with_image_target(image).unwrap())
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn post_process_pixels_encode_linear_window_output_once() {
    let mut renderer = vulkan_renderer();
    let extent = Extent2d::new(4, 4).unwrap();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let world = World::new();
    let packet = window_packet(extent, None, Color::rgb(0.25, 0.75, 1.0));
    let (linear, _) = target.draw(&mut renderer, &linear_capture(&world, packet.clone()));
    let (window, _) = target.draw(&mut renderer, &RenderInput::capture(&world, packet));
    assert_eq!(linear, [[64, 191, 255, 255]; 16]);
    assert_eq!(window, [[137, 225, 255, 255]; 16]);
    // Coverage premultiplies linear RGB before the window applies the sRGB transfer.
    for (alpha, expected) in [(0., [0, 0, 0, 0]), (0.5, [99, 165, 188, 128])] {
        let packet = window_packet(extent, None, Color::rgba(0.25, 0.75, 1., alpha));
        let (window, _) = target.draw(&mut renderer, &RenderInput::capture(&world, packet));
        for pixel in window {
            assert!(
                pixel
                    .into_iter()
                    .zip(expected)
                    .all(|(got, want)| got.abs_diff(want) <= 1),
                "{pixel:?} vs {expected:?}"
            );
        }
    }
}

struct ReadbackTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    extent: Extent2d,
}

impl ReadbackTarget {
    fn new(renderer: &Renderer, extent: Extent2d, format: wgpu::TextureFormat) -> Self {
        let texture = renderer
            .context()
            .device()
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("post_process_readback"),
                size: size(extent),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
        let view = texture.create_view(&Default::default());
        Self {
            texture,
            view,
            extent,
        }
    }

    fn draw(&self, renderer: &mut Renderer, frame: &RenderInput) -> (Vec<[u8; 4]>, RenderReport) {
        self.draw_with_world(renderer, &World::new(), frame)
    }

    fn draw_with_world(
        &self,
        renderer: &mut Renderer,
        world: &World,
        frame: &RenderInput,
    ) -> (Vec<[u8; 4]>, RenderReport) {
        let format = self.texture.format();
        let report = renderer
            .render_to_view(
                world,
                frame,
                RenderTargetView {
                    view: &self.view,
                    format,
                    extent: self.extent,
                },
            )
            .unwrap();
        let context = renderer.context();
        let mut pixels = read(
            context.device(),
            context.queue(),
            &self.texture,
            self.extent,
        );
        renderer.poll_gpu().unwrap();
        if format == wgpu::TextureFormat::Bgra8UnormSrgb {
            for pixel in &mut pixels {
                pixel.swap(0, 2);
            }
        }
        (pixels, report)
    }
}

fn assert_no_native_creates(work: WgpuNativeWorkStats) {
    assert_eq!(work.created_texture_calls, 0);
    assert_eq!(work.created_buffer_calls, 0);
}
