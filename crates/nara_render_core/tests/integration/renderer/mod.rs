use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use nara_app::{App, RuntimeInstance};
use nara_core::Mat3;
use nara_ecs::Entity;
use nara_window::{Window, WindowResolution};

use nara_render_core::{
    ExtractedView, ExtractedViews, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId,
    ViewLoadOp, ViewMapping2d, ViewportRect, WorldCanvas,
    build_render_frame_packet_with_world_canvas, graph::PassId,
};

use nara_core::Color;
use nara_ecs::World;
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderFrameTarget,
    gpu::{
        PooledTextureDescriptor, RenderInput, RenderPassContext, RenderPassRegistry,
        RenderTargetView, Renderer, TextureCacheStats, WgpuImageOutput, WgpuRenderError,
        post_process::{BloomMode, HdrSettings},
    },
};
use nara_render_core::{
    ViewDimension,
    gpu::{GpuContext, RenderPass, ViewGraph},
};
use std::sync::Arc;

const EDITOR_PASS: PassId = PassId("test.editor");

mod batch;
#[cfg(all(feature = "image-runtime", feature = "render-prepare"))]
mod image;
mod mip_streaming;
mod parallel;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fallback_viewport_clear_preserves_pixels_from_an_earlier_view() {
    use nara_render_core::{RenderFrameSourceGeneration, build_image_render_frame_packet};

    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    for (order, viewport, load) in [
        (
            0,
            ViewportRect::from_extent(extent).unwrap(),
            ViewLoadOp::Clear(Color::WHITE),
        ),
        (
            1,
            ViewportRect::new(2, 1, 3, 4).unwrap(),
            ViewLoadOp::ClearViewport(Color::BLACK),
        ),
    ] {
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(image.image()),
            order,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load,
        });
    }
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let world = World::new();
    let mut renderer = gpu();
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    let context = renderer.context();
    let pixels = read(
        context.device(),
        context.queue(),
        output.native_texture().unwrap(),
        extent,
    );
    for (index, pixel) in pixels.into_iter().enumerate() {
        let inside = (2..5).contains(&(index % 8)) && (1..5).contains(&(index / 8));
        assert_eq!(pixel, if inside { [0, 0, 0, 255] } else { [255; 4] });
    }
}

fn gpu() -> Renderer {
    Renderer::new(crate::gpu::shared_gpu(None))
}

#[cfg(feature = "debug-draw")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn debug_draw_helpers_render_in_their_own_viewports() {
    use nara_core::{Aabb3d, Mat4, Vec2, Vec3, ViewMapping3d, camera::rh::proj::directx};
    use nara_render_core::{
        DebugDraw2d, DebugDraw3d, DebugDrawPlugin, RenderFrameSourceGeneration,
        build_image_render_frame_packet, gpu::readback_rgba8,
    };
    let extent = Extent2d::new(768, 384).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderTarget::Image(image.image());
    let mut views = ExtractedViews::default();
    let left = ViewportRect::new(0, 0, 384, 384).unwrap();
    let right = ViewportRect::new(384, 0, 384, 384).unwrap();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        Entity::PLACEHOLDER,
        Default::default(),
        target,
        left,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 10., left).unwrap(),
        0,
        Some(Color::BLACK),
    ));
    let eye = Vec3::new(5., 4., 8.);
    let view = nara_core::camera::rh::view::look_to_mat4(eye, -eye.normalize(), Vec3::Y);
    let projection = directx::orthographic(-5., 5., -5., 5., 30., 0.1);
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        Entity::PLACEHOLDER,
        Default::default(),
        target,
        right,
        ViewMapping3d::new(projection * view).unwrap(),
        1,
        None,
    ));
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let mut app = App::new();
    app.add_plugin(DebugDrawPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let grid = Color::rgb(0.08, 0.12, 0.2);
    let mut flat = world.resource_mut::<DebugDraw2d>();
    flat.grid(Vec2::splat(-4.), 1., 8, 8, grid);
    flat.cross(Vec2::ZERO, 1., Color::WHITE);
    flat.arrow(Vec2::splat(-3.), Vec2::splat(3.), 0.7, Color::ORANGE);
    let mut space = world.resource_mut::<DebugDraw3d>();
    space.grid_xz(Vec3::NEG_Y, 1., 3, grid);
    space.wire_sphere(Vec3::ZERO, 1.5, Color::WHITE);
    space.wire_box(
        Aabb3d::new(Vec3::splat(-1.5), Vec3::splat(1.5)).unwrap(),
        Color::ORANGE,
    );
    space.axes(Mat4::IDENTITY, 3.);
    let mut renderer = gpu();
    *renderer.passes_mut() = world.remove_non_send::<RenderPassRegistry>().unwrap();
    renderer.passes_mut().prepare(world, &frame);
    let (output, _) = renderer
        .render_to_image(world, &RenderInput::capture(world, frame))
        .unwrap();
    let pixels = readback_rgba8(renderer.context(), output.native_texture().unwrap()).unwrap();
    let (rgba, remainder) = pixels.as_chunks::<4>();
    assert!(remainder.is_empty());
    assert_eq!(rgba.len(), (extent.width * extent.height) as usize);
    for primary in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]] {
        let mut positions = rgba
            .iter()
            .enumerate()
            .filter_map(|(index, pixel)| (*pixel == primary).then_some(index % 768));
        assert!(positions.next().is_some_and(|column| column >= 384));
        assert!(positions.all(|column| column >= 384));
    }
    assert!(
        rgba.iter()
            .enumerate()
            .any(|(index, pixel)| index % 768 < 384 && *pixel == [255; 4])
    );
    if let Some(path) = std::env::var_os("NARA_DEBUG_DRAW_CAPTURE") {
        crate::write_rgba8_png(path, extent.width, extent.height, &pixels);
    }
}

#[cfg(feature = "debug-draw")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn debug_draw_plugin_records_its_lines_in_manual_window_and_image_submissions() {
    let extent = Extent2d::new(16, 16).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let window = window_packet(extent, None, Color::BLACK);
    let frame = window.with_image_target(image).unwrap();
    let mut app = App::new();
    app.add_plugin(nara_render_core::gpu::DebugDrawPlugin)
        .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<nara_render_core::DebugDraw2d>().line(
        nara_core::Vec2::new(-0.75, 0.25),
        nara_core::Vec2::new(0.75, 0.25),
        Color::WHITE,
    );
    let mut renderer = gpu();
    let adapter = renderer.context().adapter().get_info();
    println!(
        "Manual debug draw on {:?} ({}, {:?})",
        adapter.backend, adapter.name, adapter.device_type
    );
    if std::env::var("NARA_REQUIRE_HARDWARE_GPU").as_deref() == Ok("1") {
        assert_ne!(adapter.device_type, wgpu::DeviceType::Cpu);
    }
    *renderer.passes_mut() = world.remove_non_send::<RenderPassRegistry>().unwrap();
    let texture = renderer
        .context()
        .device()
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("manual debug draw window"),
            size: size(extent),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: WgpuImageOutput::FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
    let view = texture.create_view(&Default::default());
    renderer.passes_mut().prepare(world, &window);
    renderer
        .render_to_view(
            world,
            &RenderInput::capture(world, window),
            RenderTargetView {
                view: &view,
                format: WgpuImageOutput::FORMAT,
                extent,
            },
        )
        .unwrap();
    renderer.passes_mut().prepare(world, &frame);
    let (output, _) = renderer
        .render_to_image(world, &RenderInput::capture(world, frame))
        .unwrap();
    let context = renderer.context();
    for texture in [&texture, output.native_texture().unwrap()] {
        let pixels = read(context.device(), context.queue(), texture, extent);
        assert!(pixels.iter().filter(|pixel| **pixel == [255; 4]).count() >= 8);
        assert_eq!(pixels[0], [0, 0, 0, 255]);
    }
}

#[cfg(feature = "gpu-timestamps")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_gpu_timing_carries_the_completed_frame_identity() {
    let mut renderer = gpu();
    let features = wgpu::Features::TIMESTAMP_QUERY;
    if !renderer.context().device().features().contains(features) {
        return;
    }
    let (_, input, _) = frame(false);
    let (_, report) = renderer.render_to_image(&World::new(), &input).unwrap();
    crate::gpu::wait_for_submission(renderer.context(), &report.ticket, Duration::from_secs(5));
    renderer
        .wait_for_pending_timings(Duration::from_secs(5))
        .unwrap();
    let timing = renderer.latest_gpu_timing().unwrap();
    assert_eq!(timing.source, input.packet().source_generation());
    assert_eq!(timing.frame_index, input.packet().frame_index());
    assert!(timing.duration < Duration::from_secs(5));
}

#[cfg(feature = "render-diagnostics")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn diagnostics_report_compiled_passes_and_supported_timestamp_samples() {
    let mut renderer = gpu();
    let (_, input, _) = frame(true);
    let mut world = World::new();
    let mut diagnostics = nara_render_core::gpu::RenderDiagnostics::default();
    diagnostics.set_enabled(true);
    world.insert_resource(diagnostics);
    let (_, report) = renderer.render_to_image(&world, &input).unwrap();
    crate::gpu::wait_for_submission(renderer.context(), &report.ticket, Duration::from_secs(5));
    renderer
        .wait_for_pending_timings(Duration::from_secs(5))
        .unwrap();

    let mut diagnostics = world.resource_mut::<nara_render_core::gpu::RenderDiagnostics>();
    diagnostics.presented(&renderer, input.packet(), &report);
    let frame = diagnostics.latest_frame().unwrap();
    assert_eq!(frame.frame_index, input.packet().frame_index());
    assert_eq!(
        frame.passes.as_ref(),
        [PassId("nara.view.clear"), PassId("nara.canvas")]
    );
    assert_eq!(frame.draw_calls, 1);
    assert_eq!(frame.world_instances, 0);
    let reports_residency = renderer.residency_snapshot().is_some();
    assert_eq!(frame.residency.is_some(), reports_residency);
    if renderer
        .context()
        .device()
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY)
    {
        let sampled = diagnostics.latest_pass_timings().unwrap();
        assert_eq!(sampled.frame.frame_index, frame.frame_index);
        assert_eq!(sampled.frame.source, frame.source);
        assert_eq!(sampled.passes.len(), frame.passes.len());
        let canvas = sampled
            .passes
            .iter()
            .find(|timing| timing.id == PassId("nara.canvas"))
            .unwrap();
        assert_eq!(canvas.target, frame.target);
        assert!(
            canvas
                .duration
                .is_some_and(|duration| duration <= sampled.frame.duration)
        );
        for (timing, id) in sampled.passes.iter().zip(frame.passes.iter()) {
            assert_eq!(timing.id, *id);
            assert_eq!(timing.target, frame.target);
            if let Some(duration) = timing.duration {
                assert!(duration <= sampled.frame.duration);
            }
        }
    }
    diagnostics.set_enabled(false);
    assert!(diagnostics.latest_frame().is_none());
    assert!(diagnostics.latest_pass_timings().is_none());
}

fn frame(canvas: bool) -> (RenderInput, RenderInput, Extent2d) {
    frame_for_camera(canvas, Entity::PLACEHOLDER)
}

fn frame_for_camera(canvas: bool, camera: Entity) -> (RenderInput, RenderInput, Extent2d) {
    let extent = Extent2d::new(8, 8).unwrap();
    let canvas = canvas.then(|| {
        WorldCanvas::new(4, 2)
            .unwrap()
            .with_bar_color(Color::rgb(0.0, 0.0, 1.0))
            .unwrap()
    });
    let window_frame =
        window_camera_packet(extent, canvas, Color::rgba(1.0, 0.0, 0.0, 0.25), camera);
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let image_frame = window_frame.with_image_target(image).unwrap();
    let world = World::new();
    (
        RenderInput::capture(&world, window_frame),
        RenderInput::capture(&world, image_frame),
        extent,
    )
}

fn window_packet(extent: Extent2d, canvas: Option<WorldCanvas>, clear: Color) -> RenderFramePacket {
    window_camera_packet(extent, canvas, clear, Entity::PLACEHOLDER)
}

fn window_camera_packet(
    extent: Extent2d,
    canvas: Option<WorldCanvas>,
    clear: Color,
    camera_entity: Entity,
) -> RenderFramePacket {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let window = Window::new(
        "test target",
        WindowResolution::new(extent.width, extent.height),
    );
    let scene_extent = canvas.map_or(extent, WorldCanvas::extent);
    let viewport = ViewportRect::from_extent(scene_extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Window(window.id),
        order: 0,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(clear),
    });
    let window_frame = build_render_frame_packet_with_world_canvas(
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
    window_frame
}

struct EditorOverlay(wgpu::RenderPipeline);

impl RenderPass for EditorOverlay {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let mut pass = context.begin_color_pass("test editor overlay", wgpu::LoadOp::Load);
        pass.set_pipeline(&self.0);
        pass.set_scissor_rect(4, 4, 1, 1);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

fn editor_overlay(device: &wgpu::Device, format: wgpu::TextureFormat) -> EditorOverlay {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_test_overlay_shader"),
        source: wgpu::ShaderSource::Wgsl(
            r"
            @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                let vertices = array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.));
                return vec4f(vertices[i], 0., 1.);
            }
            @fragment fn fragment() -> @location(0) vec4f { return vec4f(0., 1., 0., 1.); }
        "
            .into(),
        ),
    });
    EditorOverlay(
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nara_test_overlay_pipeline"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        }),
    )
}

struct RejectedOverlay;

impl RenderPass for RejectedOverlay {
    fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        Err(WgpuRenderError::Validation(
            "test overlay rejected the frame".into(),
        ))
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn direct_and_leased_targets_share_canvas_alpha_and_editor_overlay() {
    let mut renderer = gpu();
    let context = renderer.context().clone();
    let device = context.device();
    let queue = context.queue();
    let (direct, offscreen, extent) = frame(true);
    let format = wgpu::TextureFormat::Bgra8UnormSrgb;
    let multisampled = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("invalid external multisampled target"),
        size: size(extent),
        mip_level_count: 1,
        sample_count: 4,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let multisampled_view = multisampled.create_view(&Default::default());
    assert!(matches!(
        renderer.render_to_view(
            &World::new(),
            &direct,
            RenderTargetView {
                view: &multisampled_view,
                format,
                extent,
            },
        ),
        Err(WgpuRenderError::InvalidTarget(_))
    ));
    renderer.check_errors().unwrap();
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_test_render_target"),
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
    let target = RenderTargetView {
        view: &view,
        format,
        extent,
    };
    renderer
        .passes_mut()
        .register_overlay(EDITOR_PASS, RejectedOverlay)
        .unwrap();
    assert!(matches!(
        renderer.render_to_view(&World::new(), &direct, target),
        Err(WgpuRenderError::Validation(_))
    ));
    wait(device, None);
    renderer.passes_mut().remove_overlay(EDITOR_PASS);
    renderer
        .passes_mut()
        .register_overlay(EDITOR_PASS, editor_overlay(device, format))
        .unwrap();
    let report = renderer
        .render_to_view(&World::new(), &direct, target)
        .unwrap();
    assert_eq!(report.work.created_buffer_calls, 0);
    renderer.passes_mut().remove_overlay(EDITOR_PASS);
    renderer
        .passes_mut()
        .register_overlay(EDITOR_PASS, editor_overlay(device, WgpuImageOutput::FORMAT))
        .unwrap();
    let (output, _) = renderer.render_to_image(&World::new(), &offscreen).unwrap();
    let mut pixels = read(device, queue, &texture, extent);
    for pixel in &mut pixels {
        pixel.swap(0, 2);
    }
    assert_eq!(
        pixels,
        read(device, queue, output.native_texture().unwrap(), extent)
    );
    assert_eq!(pixels[0], [0, 0, 255, 255]);
    assert_eq!(pixels[4 * 8 + 4], [0, 255, 0, 255]);
    let premultiplied = pixels[4 * 8 + 3];
    assert!(premultiplied[0].abs_diff(137) <= 1);
    assert_eq!(premultiplied[1..], [0, 0, 64]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn output_waits_for_both_queue_and_import_owner_then_reuses_texture() {
    let mut renderer = Renderer::new(crate::gpu::isolated_gpu(None, Default::default()));
    let context = renderer.context().clone();
    let (_, input, extent) = frame(false);
    let (early, early_report) = renderer.render_to_image(&World::new(), &input).unwrap();
    drop(early);
    assert_eq!(renderer.texture_cache_stats().idle, 0);
    wait(context.device(), early_report.submission);
    renderer.poll_gpu().unwrap();
    assert_eq!(renderer.texture_cache_stats().idle, 1);
    let (output, initial) = renderer.render_to_image(&World::new(), &input).unwrap();
    let texture = output.native_texture().unwrap().clone();
    let imported = Arc::new(output);
    wait(context.device(), initial.submission);
    renderer.poll_gpu().unwrap();
    assert_eq!(renderer.texture_cache_stats().idle, 0);
    let (next, _) = renderer.render_to_image(&World::new(), &input).unwrap();
    assert_ne!(next.native_texture(), Some(&texture));
    let imported_sampler = Arc::clone(&imported);
    let (readback, sampled) = copy_to_readback(context.device(), context.queue(), &texture, extent);
    context
        .queue()
        .on_submitted_work_done(move || drop(imported_sampler));
    drop(imported);
    assert_eq!(renderer.texture_cache_stats().idle, 0);
    assert!(
        read_pixels(context.device(), readback, sampled, extent)
            .iter()
            .all(|pixel| pixel[0].abs_diff(137) <= 1 && pixel[1..] == [0, 0, 64])
    );
    assert_eq!(renderer.texture_cache_stats().idle, 1);
    let (reused, report) = renderer.render_to_image(&World::new(), &input).unwrap();
    assert_eq!(reused.native_texture(), Some(&texture));
    assert_eq!(report.work.created_texture_calls, 0);
    assert_eq!(report.work.created_buffer_calls, 0);
    wait(context.device(), report.submission);
    context.device().destroy();
    assert!(matches!(
        renderer.check_errors(),
        Err(WgpuRenderError::DeviceLost)
    ));
    assert!(next.native_texture().is_none());
    assert!(reused.native_texture().is_none());
}

struct UploadTrackingOverlay {
    clears: Arc<AtomicUsize>,
}

impl RenderPass for UploadTrackingOverlay {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let _queue = context.queue;
        let _buffer = context.upload_buffer(
            "test_editor_overlay_vertices",
            wgpu::BufferUsages::VERTEX,
            &[0u8; 16],
        )?;
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.clears.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn editor_overlay_reuses_uploaded_buffers_and_clears_caches_on_device_loss() {
    let mut renderer = Renderer::new(crate::gpu::isolated_gpu(None, Default::default()));
    let context = renderer.context().clone();
    let (_, input, _) = frame(false);
    let clears = Arc::new(AtomicUsize::new(0));
    renderer
        .passes_mut()
        .register_overlay(
            EDITOR_PASS,
            UploadTrackingOverlay {
                clears: Arc::clone(&clears),
            },
        )
        .unwrap();

    let (first_output, first) = renderer.render_to_image(&World::new(), &input).unwrap();
    assert_eq!(first.work.created_buffer_calls, 2);
    drop(first_output);
    wait(context.device(), first.submission);

    let (second_output, second) = renderer.render_to_image(&World::new(), &input).unwrap();
    assert_eq!(second.work.created_buffer_calls, 0);
    assert_eq!(second.work.created_texture_calls, 0);
    drop(second_output);
    wait(context.device(), second.submission);

    assert_eq!(clears.load(Ordering::Relaxed), 0);
    context.device().destroy();
    assert!(matches!(
        renderer.check_errors(),
        Err(WgpuRenderError::DeviceLost)
    ));
    assert_eq!(clears.load(Ordering::Relaxed), 1);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn offscreen_targets_apply_backpressure_until_a_lease_returns() {
    const MAX_ACTIVE_TEXTURES: usize = 8;

    let mut renderer = gpu();
    let context = renderer.context().clone();
    let mut world = World::new();
    world.insert_resource(nara_render_core::gpu::RenderMemoryBudget {
        max_active_textures: Some(MAX_ACTIVE_TEXTURES),
        ..Default::default()
    });
    let (_, input, _) = frame(false);
    let mut held = Vec::new();
    for _ in 0..MAX_ACTIVE_TEXTURES {
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        held.push(output);
    }
    wait(context.device(), None);
    assert!(matches!(
        renderer.render_to_image(&world, &input),
        Err(WgpuRenderError::TargetsBusy)
    ));

    let released = held.pop().unwrap();
    let texture = released.native_texture().unwrap().clone();
    drop(released);
    let (reused, report) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(reused.native_texture(), Some(&texture));
    assert_eq!(report.work.created_texture_calls, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn view_pass_cannot_replace_scene_color_in_hdr_or_direct_rendering() {
    struct ReplaceSceneColor(Arc<std::sync::Mutex<Vec<wgpu::TextureFormat>>>);

    impl nara_render_core::gpu::RenderViewPass for ReplaceSceneColor {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            self.0.lock().unwrap().push(graph.format());
            let replacement = graph.transient(
                nara_render_core::gpu::GraphResourceKey::new("test", "replacement"),
                PooledTextureDescriptor::target(graph.extent(), graph.format()),
            );
            graph.add_pass(
                PassId("test.draw"),
                nara_render_core::gpu::ViewStepId::new("main"),
                &[],
                &[replacement],
            );
            graph.set_scene_color(replacement);
            Ok(())
        }

        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: nara_render_core::gpu::ViewStepId,
            _: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            panic!("the invalid plan must fail before recording")
        }
    }

    let seen_formats = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut renderer = gpu();
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_2D,
            ReplaceSceneColor(Arc::clone(&seen_formats)),
        )
        .unwrap();
    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let format = wgpu::TextureFormat::Bgra8UnormSrgb;
    let texture = renderer
        .context()
        .device()
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_test_window_target"),
            size: size(extent),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
    let view = texture.create_view(&Default::default());
    let target = RenderTargetView {
        view: &view,
        extent,
        format,
    };
    for hdr in [false, true] {
        if hdr {
            world.entity_mut(camera).insert(HdrSettings::aces());
        }
        let input = RenderInput::capture(&world, packet.clone());
        assert!(matches!(
            renderer.render_to_view(&world, &input, target),
            Err(WgpuRenderError::InvalidTarget(
                "view pass replaced scene color with an unrelated resource"
            ))
        ));
    }
    assert_eq!(
        *seen_formats.lock().unwrap(),
        vec![format, wgpu::TextureFormat::Rgba16Float]
    );
    assert_eq!(renderer.texture_cache_stats(), TextureCacheStats::default());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_and_custom_pipelines_extract_their_views_once_per_target() {
    use nara_render_core::{
        RenderFrameSourceGeneration, ViewPipelineId, build_image_render_frame_packet,
        gpu::{GraphResourceKey, RenderViewPass, ViewPassResources, ViewStepId},
    };

    const CLEAR: ViewStepId = ViewStepId::new("clear");
    const CUSTOM: ViewPipelineId = ViewPipelineId::new("test.custom");

    struct CameraPass {
        id: PassId,
        camera: Entity,
        calls: Arc<AtomicUsize>,
    }

    impl RenderViewPass for CameraPass {
        fn extract(
            &mut self,
            _: &World,
            frame: &RenderFramePacket,
            _: &dyn Fn(RenderViewId, &'static str) -> bool,
        ) {
            let [view] = frame.views() else {
                panic!("one view for this pipeline");
            };
            assert_eq!(view.camera_entity, self.camera);
            self.calls.fetch_add(1, Ordering::Relaxed);
        }

        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            assert_eq!(view.camera_entity, self.camera);
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(self.id, CLEAR, &[], &[color]);
            graph.set_scene_color(color);
            Ok(())
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            step: ViewStepId,
            bindings: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            assert_eq!(step, CLEAR);
            assert_eq!(context.frame.views(), &[*view]);
            let color = bindings.write(GraphResourceKey::SCENE_COLOR)?.target;
            drop(nara_render_core::gpu::begin_color_pass(
                context.encoder,
                color.view,
                self.id.0,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            ));
            Ok(())
        }
    }

    let mut renderer = gpu();
    let mut world = World::new();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    let mut counters = Vec::new();
    let passes = [PassId("test.stock"), PassId("test.custom")];
    for (order, (pipeline, id)) in [ViewPipelineId::RENDER_2D, CUSTOM]
        .into_iter()
        .zip(passes)
        .enumerate()
    {
        let mut camera = world.spawn_empty();
        if pipeline == CUSTOM {
            camera.insert(pipeline);
        }
        let camera = camera.id();
        let calls = Arc::new(AtomicUsize::new(0));
        renderer
            .passes_mut()
            .register_view_pass(
                pipeline,
                CameraPass {
                    id,
                    camera,
                    calls: Arc::clone(&calls),
                },
            )
            .unwrap();
        counters.push(calls);
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: order as i32,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: if order == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(&world, packet);
    let (_, report) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(report.pass_ids(RenderFrameTarget::Image(image)), passes);
    assert!(
        counters
            .iter()
            .all(|calls| calls.load(Ordering::Relaxed) == 1)
    );
    renderer.poll_gpu().unwrap();
    renderer.check_errors().unwrap();
}

struct UploadScratch {
    x: u32,
    pixel: [u8; 4],
}

impl RenderPass for UploadScratch {
    fn needs_target_copy_dst(&self) -> bool {
        true
    }

    fn scratch_textures(
        &self,
        _: &GpuContext,
        _: &World,
        _: &RenderFramePacket,
        _: Extent2d,
        format: wgpu::TextureFormat,
    ) -> Vec<PooledTextureDescriptor> {
        vec![PooledTextureDescriptor {
            usage: wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(Extent2d::new(1, 1).unwrap(), format)
        }]
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let scratch = context
            .scratch_texture(0)?
            .texture
            .ok_or(WgpuRenderError::DeviceLost)?;
        context.write_texture(
            scratch.as_image_copy(),
            &self.pixel,
            Default::default(),
            scratch.size(),
        );
        context.encoder.copy_texture_to_texture(
            scratch.as_image_copy(),
            wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d {
                    x: self.x,
                    y: 0,
                    z: 0,
                },
                ..context.target.view.texture().as_image_copy()
            },
            scratch.size(),
        );
        Ok(())
    }
}

fn unorm_window_texture(gpu: &GpuContext, extent: Extent2d) -> wgpu::Texture {
    gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("immutable UNORM overlay test"),
        size: size(extent),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

#[test]
#[ignore = "requires Vulkan"]
fn vulkan_draw_only_overlay_aliases_sequential_unorm_windows() {
    use nara_render_core::{
        RenderFrameBuilder, RenderFrameSourceGeneration, gpu::RenderMemoryBudget,
    };
    let gpu = crate::gpu::shared_gpu(Some(wgpu::Backends::VULKAN));
    let mut renderer = Renderer::new(gpu.clone());
    let extent = Extent2d::new(1920, 1080).unwrap();
    let windows = [1, 2].map(|id| {
        Window::new(
            "overlay",
            WindowResolution::new(extent.width, extent.height),
        )
        .with_id(nara_window::WindowId::new(id))
    });
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    for window in &windows {
        builder.add_window(window, true);
    }
    let batch = builder.build().unwrap();
    assert_eq!(batch.packets().len(), 2);
    let textures = windows
        .each_ref()
        .map(|_| unorm_window_texture(&gpu, extent));
    let outputs = textures
        .each_ref()
        .map(|texture| texture.create_view(&Default::default()));
    let targets = [0, 1].map(|i| {
        (
            windows[i].id,
            RenderTargetView {
                view: &outputs[i],
                extent,
                format: textures[i].format(),
            },
        )
    });
    renderer
        .passes_mut()
        .register_overlay(
            EDITOR_PASS,
            editor_overlay(gpu.device(), wgpu::TextureFormat::Rgba8UnormSrgb),
        )
        .unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        max_active_texture_bytes: Some(8 * 1024 * 1024),
        ..Default::default()
    });
    let result = renderer.render_frame(&world, &batch, &targets).unwrap();
    assert_eq!(result.report.work.created_texture_calls, 1);
    for texture in &textures {
        let pixels = read(gpu.device(), gpu.queue(), texture, extent);
        assert_eq!(pixels[4 * extent.width as usize + 4], [0, 255, 0, 255]);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires Vulkan"]
fn vulkan_view_overlay_copies_to_direct_and_canvas_unorm_colors() {
    let gpu = crate::gpu::shared_gpu(Some(wgpu::Backends::VULKAN));
    let mut renderer = Renderer::new(gpu.clone());
    let extent = Extent2d::new(2, 1).unwrap();
    let red = [255, 0, 0, 255];
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::TwoD,
            PassId("test.copy"),
            UploadScratch { x: 0, pixel: red },
        )
        .unwrap();
    let world = World::new();
    for canvas in [None, Some(WorldCanvas::new(2, 1).unwrap())] {
        let input = RenderInput::capture(&world, window_packet(extent, canvas, Color::BLACK));
        let texture = unorm_window_texture(&gpu, extent);
        let view = texture.create_view(&Default::default());
        renderer
            .render_to_view(
                &world,
                &input,
                RenderTargetView {
                    view: &view,
                    extent,
                    format: texture.format(),
                },
            )
            .unwrap();
        assert_eq!(
            read(gpu.device(), gpu.queue(), &texture, extent),
            [red, [0, 0, 0, 255]]
        );
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn overlays_can_upload_to_distinct_scratch_textures_in_one_submission() {
    // Direct sRGB needs two scratch textures. UNORM also needs the presentation
    // intermediate that receives both copies before the final transfer.
    for (format, allocations) in [
        (wgpu::TextureFormat::Rgba8UnormSrgb, 2),
        (wgpu::TextureFormat::Rgba8Unorm, 3),
    ] {
        let mut renderer = gpu();
        let extent = Extent2d::new(2, 1).unwrap();
        let world = World::new();
        let input = RenderInput::capture(&world, window_packet(extent, None, Color::BLACK));
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];
        for (id, overlay) in [
            (PassId("test.red"), UploadScratch { x: 0, pixel: red }),
            (PassId("test.green"), UploadScratch { x: 1, pixel: green }),
        ] {
            renderer.passes_mut().register_overlay(id, overlay).unwrap();
        }
        let gpu = renderer.context().clone();
        let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("overlay upload readback"),
            size: size(extent),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&Default::default());
        let report = renderer
            .render_to_view(
                &world,
                &input,
                RenderTargetView {
                    view: &view,
                    extent,
                    format: texture.format(),
                },
            )
            .unwrap();
        assert_eq!(
            read(gpu.device(), gpu.queue(), &texture, extent),
            [red, green]
        );
        assert_eq!(report.work.created_texture_calls, allocations);
        let warm = renderer
            .render_to_view(
                &world,
                &input,
                RenderTargetView {
                    view: &view,
                    extent,
                    format: texture.format(),
                },
            )
            .unwrap();
        assert_eq!(
            read(gpu.device(), gpu.queue(), &texture, extent),
            [red, green]
        );
        assert_eq!(warm.work.created_texture_calls, 0);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn a_rejected_late_overlay_aborts_once_and_discards_view_attachments() {
    use std::{cell::Cell, rc::Rc};

    struct ScratchView;
    impl nara_render_core::gpu::RenderViewPass for ScratchView {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let color = graph.next_version(graph.scene_color());
            let depth = graph.transient(
                nara_render_core::gpu::GraphResourceKey::new("test", "depth"),
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    ..PooledTextureDescriptor::target(
                        graph.extent(),
                        wgpu::TextureFormat::Depth32Float,
                    )
                },
            );
            graph.add_pass(
                PassId("test.scratch"),
                nara_render_core::gpu::ViewStepId::new("main"),
                &[],
                &[color, depth],
            );
            graph.set_scene_color(color);
            Ok(())
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: nara_render_core::gpu::ViewStepId,
            pass: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            assert_eq!(
                pass.write(nara_render_core::gpu::GraphResourceKey::new(
                    "test", "depth"
                ))?
                .target
                .format,
                wgpu::TextureFormat::Depth32Float
            );
            context.clear(Color::BLACK);
            Ok(())
        }
    }

    #[derive(Default)]
    struct Lifecycle {
        begins: Cell<usize>,
        aborts: Cell<usize>,
        reject: Cell<bool>,
    }
    struct Overlay(Rc<Lifecycle>);
    impl RenderPass for Overlay {
        fn begin_frame(&mut self) {
            self.0.begins.set(self.0.begins.get() + 1);
        }

        fn abort_frame(&mut self) {
            self.0.aborts.set(self.0.aborts.get() + 1);
        }

        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            if self.0.reject.replace(false) {
                return Err(WgpuRenderError::InvalidTarget("rejected late overlay"));
            }
            Ok(())
        }
    }

    let mut renderer = gpu();
    let (_, input, _) = frame(false);
    let mut world = World::new();
    let first = renderer.render_to_image(&world, &input).unwrap();
    crate::gpu::wait_for_submission(renderer.context(), &first.1.ticket, Duration::from_secs(5));
    drop(first.0);
    let lifecycle = Rc::new(Lifecycle::default());
    lifecycle.reject.set(true);
    let mut late = RenderPassRegistry::default();
    late.register_view_pass(nara_render_core::ViewPipelineId::RENDER_2D, ScratchView)
        .unwrap();
    late.register_overlay(PassId("test.late"), Overlay(Rc::clone(&lifecycle)))
        .unwrap();
    world.insert_non_send(late);
    renderer.adopt_passes(&mut world).unwrap();

    assert!(matches!(
        renderer.render_to_image(&world, &input),
        Err(WgpuRenderError::InvalidTarget("rejected late overlay"))
    ));
    assert_eq!((lifecycle.begins.get(), lifecycle.aborts.get()), (1, 1));
    assert_eq!(renderer.texture_cache_stats().idle, 0);
    let (output, retry) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(retry.work.created_texture_calls, 2);
    assert_eq!((lifecycle.begins.get(), lifecycle.aborts.get()), (2, 1));
    drop(output);
    crate::gpu::wait_for_submission(renderer.context(), &retry.ticket, Duration::from_secs(5));
    let (_, warm) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(warm.work.created_texture_calls, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn oversized_submissions_report_capacity_even_with_an_empty_pool() {
    const TEST_ACTIVE_CAP: usize = 8;
    struct ScratchTextures;
    impl nara_render_core::gpu::RenderViewPass for ScratchTextures {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let descriptor =
                PooledTextureDescriptor::target(graph.extent(), wgpu::TextureFormat::Rgba16Float);
            let writes: Vec<_> = (0..TEST_ACTIVE_CAP)
                .map(|index| {
                    graph.transient(
                        nara_render_core::gpu::GraphResourceKey::new("test", "over_budget")
                            .indexed(index),
                        descriptor,
                    )
                })
                .collect();
            graph.add_pass(
                PassId("test.over_budget"),
                nara_render_core::gpu::ViewStepId::new("main"),
                &[],
                &writes,
            );
            Ok(())
        }

        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: nara_render_core::gpu::ViewStepId,
            _: nara_render_core::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let mut renderer = gpu();
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_2D, ScratchTextures)
        .unwrap();
    let mut world = World::new();
    world.insert_resource(nara_render_core::gpu::RenderMemoryBudget {
        max_active_textures: Some(TEST_ACTIVE_CAP),
        ..Default::default()
    });
    let (_, input, _) = frame(false);
    assert!(matches!(
        renderer.render_to_image(&world, &input),
        Err(WgpuRenderError::Capacity("render frame texture leases"))
    ));
    assert_eq!(renderer.texture_cache_stats().idle, 0);
}

fn size(extent: Extent2d) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: extent.width,
        height: extent.height,
        depth_or_array_layers: 1,
    }
}

fn wait(device: &wgpu::Device, submission: Option<wgpu::SubmissionIndex>) {
    device
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(5)),
        })
        .unwrap();
}

fn read(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    extent: Extent2d,
) -> Vec<[u8; 4]> {
    let (buffer, submission) = copy_to_readback(device, queue, texture, extent);
    read_pixels(device, buffer, submission, extent)
}

fn copy_to_readback(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    extent: Extent2d,
) -> (wgpu::Buffer, Option<wgpu::SubmissionIndex>) {
    let row_stride = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_test_readback"),
        size: u64::from(row_stride) * u64::from(extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = nara_render_core::gpu::create_command_encoder(device, "nara_test_readback");
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_stride),
                rows_per_image: None,
            },
        },
        size(extent),
    );
    let submission = queue.submit([encoder.finish()]);
    (buffer, submission)
}

fn read_pixels(
    device: &wgpu::Device,
    buffer: wgpu::Buffer,
    submission: Option<wgpu::SubmissionIndex>,
    extent: Extent2d,
) -> Vec<[u8; 4]> {
    let row_stride = (buffer.size() / u64::from(extent.height)) as usize;
    let (mapped, received) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
    wait(device, submission);
    received
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    buffer
        .slice(..)
        .get_mapped_range()
        .unwrap()
        .chunks_exact(row_stride)
        .flat_map(|row| row[..extent.width as usize * 4].as_chunks::<4>().0.iter())
        .copied()
        .collect()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn persistent_pipeline_cache_round_trips_and_hits_on_vulkan() {
    use nara_render_core::gpu::{
        GpuDeviceRequirements, PipelineCacheConfig, RasterPipeline,
        default_pipeline_cache_fingerprint, wgpu,
    };
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = TempDir(std::env::temp_dir().join(format!(
        "nara-render-core-pso-cache-{}-{stamp}",
        std::process::id()
    )));
    let fp = default_pipeline_cache_fingerprint("nara_test");
    let config = PipelineCacheConfig::in_dir(&dir.0, "nara_test", fp);
    let cache_path = config.cache_path().unwrap();

    let open = |backends, cache_cfg| {
        crate::gpu::isolated_gpu(
            Some(backends),
            GpuDeviceRequirements {
                pipeline_cache: Some(cache_cfg),
                ..Default::default()
            },
        )
    };
    if cfg!(target_os = "macos") {
        // NPLC v1 only persists Vulkan pipeline caches.
        let metal = open(wgpu::Backends::METAL, config);
        assert_eq!(metal.adapter().get_info().backend, wgpu::Backend::Metal);
        assert!(metal.pipeline_cache().is_none());
        return;
    }

    let build_pipeline = |context: &GpuContext| {
        let shader = context
            .device()
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_pso_cache_test"),
                source: wgpu::ShaderSource::Wgsl(
                    "@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> { \
                        var p = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0)); \
                        return vec4(p[i], 0.0, 1.0); \
                     } \
                     @fragment fn fs() -> @location(0) vec4<f32> { return vec4(1.0, 0.5, 0.25, 1.0); }"
                        .into(),
                ),
            });
        RasterPipeline {
            vertex: (&shader, "vs"),
            cache: context.pipeline_cache(),
            ..RasterPipeline::fullscreen(
                "nara_pso_cache_test",
                &shader,
                "fs",
                &[Some(wgpu::TextureFormat::Rgba8UnormSrgb.into())],
            )
        }
        .create(context.device())
    };

    let cold = open(wgpu::Backends::VULKAN, config.clone());
    assert_eq!(cold.adapter().get_info().backend, wgpu::Backend::Vulkan);
    assert!(cold.pipeline_cache().is_some());
    let cold_stats = cold.persistent_pipeline_cache().unwrap().stats();
    assert_eq!((cold_stats.creations, cold_stats.hits), (1, 0));
    let _pipeline = build_pipeline(&cold);
    cold.flush_pipeline_cache().unwrap();
    let bytes = std::fs::read(&cache_path).unwrap();
    assert_eq!(&bytes[..8], b"NPLC\x01\0\0\0");
    assert!(bytes.len() > 80, "expected non-empty NPLC v1 payload");
    drop(cold);

    let warm = open(wgpu::Backends::VULKAN, config);
    assert!(warm.pipeline_cache().is_some());
    let warm_stats = warm.persistent_pipeline_cache().unwrap().stats();
    assert_eq!(warm_stats.creations, 1);
    assert_eq!(warm_stats.hits, 1);
    let _warm_pipeline = build_pipeline(&warm);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn immutable_unorm_window_encodes_linear_gray_after_graph_admission() {
    use nara_render_core::gpu::RenderMemoryBudget;
    let mut renderer = gpu();
    let gpu = renderer.context().clone();
    let info = gpu.adapter().get_info();
    eprintln!("Immutable UNORM on {:?} {}", info.backend, info.name);
    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    let packet = window_packet(extent, None, Color::rgb(0.5, 0.18, 0.0));
    let input = RenderInput::capture(&world, packet);
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_test_immutable_unorm"),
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
    let target = RenderTargetView {
        view: &view,
        format,
        extent,
    };
    world.insert_resource(RenderMemoryBudget {
        max_active_texture_bytes: Some(255),
        ..Default::default()
    });
    let before = renderer.texture_cache_stats();
    assert!(matches!(
        renderer.render_to_view(&world, &input, target),
        Err(WgpuRenderError::ByteBudget {
            requested: 256,
            limit: 255,
            ..
        })
    ));
    assert_eq!(renderer.texture_cache_stats(), before);
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_active_texture_bytes = Some(256);
    renderer.render_to_view(&world, &input, target).unwrap();
    for [r, g, b, a] in read(gpu.device(), gpu.queue(), &texture, extent) {
        assert!(r.abs_diff(188) <= 1 && g.abs_diff(118) <= 1, "{r}, {g}");
        assert_eq!([b, a], [0, 255]);
    }
}
