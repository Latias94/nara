use nara_render_core::gpu::{
    BloomSettings, RenderViewPass, ScreenFadeSettings, VignetteSettings, premultiplied_clear_color,
};

use super::*;

mod after_bloom;
mod chain;
#[cfg(feature = "shader-wesl")]
mod scene_inputs;
mod view_scope;

#[test]
fn post_process_presets_select_tone_mapping_and_default_effects() {
    use nara_render_core::prelude::{BloomMode, HdrSettings, ToneMapping};

    assert_eq!(HdrSettings::linear(), HdrSettings::default());
    assert_eq!(HdrSettings::linear().tone_mapping, ToneMapping::None);
    for (hdr, tone_mapping) in [
        (HdrSettings::agx(), ToneMapping::AgX),
        (HdrSettings::aces(), ToneMapping::Aces),
    ] {
        assert_eq!(hdr.tone_mapping, tone_mapping);
    }
    let fade = ScreenFadeSettings::default();
    let settings = PostProcessSettings::default().with_screen_fade(fade);
    assert!(!settings.is_active());
    let bloom = BloomSettings::default();
    assert_eq!(bloom.mode, BloomMode::MipChain);
    let vignette = VignetteSettings::default();
    let settings = settings.with_bloom(bloom).with_vignette(vignette);
    assert_eq!(settings.bloom, Some(bloom));
    assert_eq!(settings.vignette, Some(vignette));
    assert_eq!(settings.screen_fade, Some(fade));
    assert!(settings.has_bloom());
    assert!(settings.is_active());
}

fn vulkan_renderer() -> Renderer {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::VULKAN;
    let context = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    assert_eq!(context.adapter().get_info().backend, wgpu::Backend::Vulkan);
    Renderer::new(context)
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn post_process_resources_toggle_stock_passes_and_grade_pixels() {
    use nara_render_core::prelude::{ColorGradingSettings, FxaaSettings};

    let extent = Extent2d::new(8, 8).unwrap();
    let packet = window_packet(extent, None, Color::rgb(0.25, 0.0, 0.0));
    let target_id = packet.target();
    let mut world = World::new();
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
    world.insert_resource(FxaaSettings::default());
    world.insert_resource(ColorGradingSettings {
        saturation: 0.0,
        ..Default::default()
    });
    let (graded, report) = draw(&mut renderer, &world);
    assert!(
        report
            .pass_ids(target_id)
            .contains(&PassId("nara.color_grading"))
    );
    assert!(report.pass_ids(target_id).contains(&PassId("nara.fxaa")));
    assert!(baseline[0][0] > baseline[0][1]);
    assert_eq!(graded[0][0], graded[0][1]);
    assert_eq!(graded[0][1], graded[0][2]);
    assert!(graded[0][0] > 0);

    world.resource_mut::<ColorGradingSettings>().enabled = false;
    world.resource_mut::<FxaaSettings>().enabled = false;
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
    nara_render_core::gpu::write_rgba8_png(
        &path,
        width as u32,
        height as u32,
        bytemuck::cast_slice(&pixels),
    )
    .unwrap();
    println!("Readback proof written to {}", path.display());
}

fn viewport_packet(
    extent: Extent2d,
    canvas: Option<WorldCanvas>,
    world_views: impl IntoIterator<Item = (ViewportRect, ViewLoadOp)>,
) -> RenderFramePacket {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let window = Window::new(
        "post process",
        WindowResolution::new(extent.width, extent.height),
    );
    let mut views = ExtractedViews::default();
    for (order, (viewport, load)) in world_views.into_iter().enumerate() {
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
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
    let packet = window_packet(extent, None, Color::rgba(0.125, 0.125, 0.125, 0.5));
    let mut world = World::new();
    let absent = RenderInput::capture(&world, packet.clone());
    let bloom = BloomSettings {
        mode: BloomMode::Classic,
        threshold: 1.0,
        intensity: 4.0,
        radius: 8.0,
    };
    world.insert_resource(PostProcessSettings {
        bloom: Some(BloomSettings {
            intensity: 0.0,
            ..bloom
        }),
        vignette: Some(VignetteSettings {
            intensity: 0.0,
            smoothness: 0.5,
            ..Default::default()
        }),
        screen_fade: Some(ScreenFadeSettings {
            color: Color::WHITE,
            alpha: 0.0,
        }),
    });
    let zero = RenderInput::capture(&world, packet.clone());
    world.insert_resource(PostProcessSettings {
        bloom: Some(bloom),
        ..Default::default()
    });
    let active = RenderInput::capture(&world, packet.clone());
    world.resource_mut::<PostProcessSettings>().bloom = Some(BloomSettings {
        radius: 0.0,
        ..bloom
    });
    let local = RenderInput::capture(&world, packet.clone());
    world.resource_mut::<PostProcessSettings>().bloom = Some(BloomSettings {
        intensity: 0.0002,
        ..bloom
    });
    let bounded_hdr = RenderInput::capture(&world, packet.clone());
    let overflowing_hdr = RenderInput::capture(&world, packet);
    assert_eq!(absent.post_process(), PostProcessSettings::default());
    assert!(!zero.post_process().is_active());
    assert_eq!(active.post_process().bloom, Some(bloom));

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
    let [aces, agx] = [ToneMapping::Aces, ToneMapping::AgX].map(|tone_mapping| {
        world.insert_resource(HdrSettings { tone_mapping });
        let [opaque, translucent, transparent] = [1.0, 0.5, 0.0].map(|alpha| {
            let packet = window_packet(extent, None, Color::rgba(2.0, 2.0, 2.0, alpha));
            let input = RenderInput::capture(&world, packet);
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
    let packet = window_packet(extent, None, Color::rgba(0.125, 0.125, 0.125, 0.5));
    let mut world = World::new();
    let without_bloom = RenderInput::capture(&world, packet.clone());
    let [local, wide] = [0.0, 16.0].map(|radius| {
        world.insert_resource(PostProcessSettings {
            bloom: Some(BloomSettings {
                mode: BloomMode::MipChain,
                threshold: 1.0,
                intensity: 1.0,
                radius,
            }),
            ..Default::default()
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
    let packet = window_packet(extent, None, Color::rgba(1.0, 1.0, 1.0, 0.5));
    let mut world = World::new();
    world.insert_resource(PostProcessSettings {
        vignette: Some(VignetteSettings {
            intensity: 1.0,
            smoothness: 0.5,
            ..Default::default()
        }),
        ..Default::default()
    });
    let input = RenderInput::capture(&world, packet);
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
    world.insert_resource(PostProcessSettings {
        vignette: Some(VignetteSettings {
            intensity: 1.0,
            smoothness: 1.0,
            ..Default::default()
        }),
        ..Default::default()
    });
    let mut renderer = gpu();
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Rgba8Unorm);
    let [bounded, overflowing] = [65_504.0, f32::INFINITY].map(|red| {
        let packet = window_packet(extent, None, Color::rgb(red, 0.0, 0.0));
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
    const MAX_ACTIVE_TEXTURES: usize = nara_render_core::gpu::TextureCache::MAX_ACTIVE;

    let mut renderer = gpu();
    let context = renderer.context().clone();
    let (window, image, extent) = frame(true);
    let target = ReadbackTarget::new(&renderer, extent, wgpu::TextureFormat::Bgra8UnormSrgb);
    let mut world = World::new();
    world.insert_resource(PostProcessSettings {
        vignette: Some(VignetteSettings {
            intensity: 1.0,
            smoothness: 0.5,
            ..Default::default()
        }),
        screen_fade: Some(ScreenFadeSettings {
            color: Color::rgba(0.0, 1.0, 0.0, 0.5),
            alpha: 0.5,
        }),
        ..Default::default()
    });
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
        held.push(renderer.render_to_image(&World::new(), &plain).unwrap().0);
    }
    wait(context.device(), None);
    renderer.poll_gpu().unwrap();
    let cache = renderer.texture_cache_stats();
    assert!(matches!(
        renderer.render_to_image(&World::new(), &effects),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(renderer.texture_cache_stats(), cache);
    drop(held.pop());
    let (reused, report) = renderer.render_to_image(&World::new(), &effects).unwrap();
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
