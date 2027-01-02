use nara_core::{Color, Vec2};
use nara_ecs::Entity;
use nara_render_core::RenderViewId;
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
    ViewLoadOp, ViewMapping3d, frame::build_render_frame_packet_for_source,
    runtime_integration::PresentedDepthPanels,
};
use nara_window::{CursorIcon, WindowResolution};

use super::*;
use crate::UiDocument;

#[cfg(not(target_family = "wasm"))]
mod depth_clear;
#[cfg(all(not(target_family = "wasm"), feature = "world-ui"))]
mod multiview;
#[cfg(any(unix, windows))]
mod pressure;
#[cfg(not(target_family = "wasm"))]
mod screen_overlay_resources;
#[cfg(not(target_family = "wasm"))]
mod screen_overlay_text;
mod text;

#[test]
fn single_sided_panel_faces_the_camera_even_when_its_center_is_behind_the_eye() {
    let projection =
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
    let view = view(projection);
    let transform = Mat4::from_translation(Vec3::new(-0.5, 0.0, 0.25))
        * Mat4::from_rotation_y(std::f32::consts::FRAC_PI_4);
    assert!(
        view.world_to_viewport_3d(transform.w_axis.truncate())
            .is_none()
    );

    let ray = view.viewport_to_ray(Vec2::splat(50.0)).unwrap();
    let hit = panel(transform).intersect_world_ray(ray).unwrap();
    assert!(hit.front_facing);
    assert!(front_facing(projection, transform));

    let mirrored = transform * Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    assert!(panel(mirrored).intersect_world_ray(ray).is_none());
    assert!(!front_facing(projection, mirrored));
}

#[test]
fn panel_facing_agrees_with_world_ray_under_orthographic_and_reflected_projections() {
    let projection =
        nara_core::camera::rh::proj::directx::orthographic(-1.0, 1.0, -1.0, 1.0, 10.0, 0.1);
    let transform = Mat4::from_translation(-2.0 * Vec3::Z);
    let mirrored = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    for projection in [projection, mirrored * projection] {
        let view = view(projection);
        let ray = view.viewport_to_ray(Vec2::splat(50.0)).unwrap();
        assert!(panel(transform).intersect_world_ray(ray).is_some());
        assert!(front_facing(projection, transform));
        assert!(
            panel(transform * mirrored)
                .intersect_world_ray(ray)
                .is_none()
        );
        assert!(!front_facing(projection, transform * mirrored));
    }
}

fn view(projection: Mat4) -> ExtractedView {
    ExtractedView {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
        mapping: ViewMapping3d::new(projection).unwrap().into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    }
}

fn panel(transform: Mat4) -> UiSurfaceMode {
    UiSurfaceMode::WorldSpace3d {
        transform,
        size_meters: Vec2::splat(2.0),
        resolution: Extent2d::new(100, 100).unwrap(),
        double_sided: false,
        depth_test: true,
    }
}

fn document() -> UiDocument {
    UiDocument::from_fretb(include_bytes!("../../fixtures/simple.fretb"), "PanelButton").unwrap()
}

#[test]
fn backdrop_fallback_preserves_paint_and_reuses_the_filtered_draw_list() {
    let mut source = DrawList::new();
    let bounds = fret_render::Rect::new(0.0, 0.0, 12.0, 12.0);
    source.push(DrawCmd::BackdropBlur {
        bounds,
        corners: Default::default(),
        radius: 4.0,
        opacity: 0.8,
        saturation: 1.0,
    });
    source.push_quad(
        bounds,
        fret_render::Color::WHITE,
        Default::default(),
        1.0,
        Default::default(),
    );
    let mut fallback = BackdropFallback::default();
    let filtered = fallback.draw_list(&source, false);
    let key = filtered.cache_key();
    assert!(matches!(
        filtered.commands(),
        [
            DrawCmd::BackdropBlur { opacity: 0.0, .. },
            DrawCmd::SdfQuad { .. }
        ]
    ));
    assert_eq!(fallback.draw_list(&source, false).cache_key(), key);
    assert_eq!(
        fallback.draw_list(&source, true).cache_key(),
        source.cache_key()
    );
    assert!(matches!(
        source.commands()[0],
        DrawCmd::BackdropBlur { opacity: 0.8, .. }
    ));

    source.clear();
    assert_eq!(
        fallback.draw_list(&source, false).cache_key(),
        source.cache_key()
    );
}

#[test]
fn screen_draws_low_z_first_and_breaks_ties_by_mount_order() {
    let mut ui = Ui::default();
    let mode = UiSurfaceMode::ScreenOverlay {
        target: RenderTarget::PrimaryWindow,
    };
    let top = ui.mount(document(), mode);
    let first_tie = ui.mount(document(), mode);
    let second_tie = ui.mount(document(), mode);
    let bottom = ui.mount(document(), mode);
    assert!(ui.set_overlay_z_order(top, 5));
    assert!(ui.set_overlay_z_order(bottom, -5));
    let mut order = Vec::new();
    OverlayKind::Screen.draw_order(&ui.surfaces.borrow(), None, &mut order);
    assert_eq!(
        order.iter().map(|entry| entry.ui).collect::<Vec<_>>(),
        [bottom, first_tie, second_tie, top]
    );
}

#[test]
fn safe_area_mode_changes_the_root_insets_in_logical_pixels() {
    let target = RenderTarget::PrimaryWindow;
    let mut ui = Ui::default();
    let id = ui.mount(document(), UiSurfaceMode::ScreenOverlay { target });
    let draw = DrawSurface {
        surface: UiSurface::ScreenOverlay {
            width: 180.0,
            height: 120.0,
            scale_factor: 2.0,
        },
        safe_area: WindowSafeAreaInsets {
            left: 24.0,
            top: 16.0,
            right: 4.0,
            bottom: 6.0,
        },
        view: None,
        depth: false,
    };
    let check = |ui: &Ui, expected| {
        let mut surfaces = ui.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&id).unwrap();
        surface
            .document
            .prepare_surface(draw.metrics(surface.safe_area_mode), draw.surface, 0.0)
            .unwrap();
        let child = surface.document.tree().children(surface.document.root())[0];
        let bounds = surface.document.tree().bounds(child).unwrap();
        assert_eq!([bounds.x, bounds.y], expected);
    };
    check(&ui, [12.0, 8.0]);
    assert!(ui.set_safe_area_mode(id, UiSafeAreaMode::IgnoreInsets));
    check(&ui, [0.0, 0.0]);
    assert!(ui.set_safe_area_mode(id, UiSafeAreaMode::ApplyInsets));
    check(&ui, [12.0, 8.0]);
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn ui_gpu() -> nara_render_core::gpu::GpuContext {
    use nara_render_core::gpu::{GpuContext, GpuDeviceRequirements};

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    let expected = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("vulkan") => Some((wgpu::Backends::VULKAN, wgpu::Backend::Vulkan)),
        Ok("dx12") => Some((wgpu::Backends::DX12, wgpu::Backend::Dx12)),
        _ => None,
    };
    if let Some((backends, _)) = expected {
        descriptor.backends = backends;
    }
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(descriptor),
        None,
        GpuDeviceRequirements {
            required_features: WgpuUiRenderer::required_features(),
            required_limits: WgpuUiRenderer::required_limits(),
            ..Default::default()
        },
    )
    .unwrap();
    if let Some((_, backend)) = expected {
        assert_eq!(gpu.adapter().get_info().backend, backend);
    }
    gpu
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn begin_frame_evicts_unmounted_or_reassigned_world_panel_gpu_state() {
    let gpu = ui_gpu();
    let mut ui = Ui::default();
    let world_panel = panel(Mat4::IDENTITY);
    let unmounted = ui.mount(document(), world_panel);
    let reassigned = ui.mount(document(), world_panel);
    let retained = ui.mount(document(), world_panel);
    let mut overlay = FretOverlay::new(&ui, OverlayKind::World);
    for id in [unmounted, reassigned, retained] {
        overlay.gpu.insert(
            id,
            SurfaceGpu::new(
                &gpu,
                crate::overlay::FretBudget::for_adapter(gpu.adapter()),
                Default::default(),
            )
            .unwrap(),
        );
    }
    ui.unmount(unmounted).unwrap();
    assert!(ui.set_surface(
        reassigned,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow
        }
    ));

    overlay.begin_frame();

    assert_eq!(overlay.gpu.keys().copied().collect::<Vec<_>>(), [retained]);
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn shrunk_view_count_releases_unused_pass_states() {
    let context = ui_gpu();
    let mut gpu = SurfaceGpu::new(
        &context,
        crate::overlay::FretBudget::for_adapter(context.adapter()),
        Default::default(),
    )
    .unwrap();
    let window = RenderTarget::Window(WindowId::PRIMARY);
    let mask = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    gpu.states
        .resize_with(3, || gpu.renderer.create_pass_state());
    gpu.prepared_targets = 3;
    gpu.retire_unused_pass_states(Some(window));
    assert_eq!(gpu.states.len(), 3);

    // An unrelated target submission (such as an offscreen mask pass) must keep warm pass states.
    gpu.prepared_targets = 0;
    gpu.retire_unused_pass_states(Some(mask));
    assert_eq!(gpu.states.len(), 3);

    // Shrinking the active target's view count retires the excess pass states immediately.
    gpu.prepared_targets = 1;
    gpu.retire_unused_pass_states(Some(window));
    assert_eq!(gpu.states.len(), 1);
    assert_eq!(gpu.prepared_targets, 1);

    // Invalidating the last active target releases its remaining pass state.
    gpu.retire_target_pass_states(window);
    assert!(gpu.states.is_empty());
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn scaled_backdrop_admission_rejects_reload_and_keeps_warm_textures_drawable() {
    use crate::mounted_asset::{UiBundlePatch, UiResources};
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_render_core::gpu::{RenderInput, RenderTargetView, Renderer};
    use std::sync::Arc;

    let gpu = ui_gpu();
    let window = Window {
        resolution: WindowResolution::new(128, 128).with_scale_factor(2.0),
        ..Default::default()
    };
    let extent = Extent2d::new(128, 128).unwrap();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let color = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("Fret reload admission test"),
        size: wgpu::Extent3d {
            width: 128,
            height: 128,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let color_view = color.create_view(&Default::default());
    let image = |rgba: [u8; 4]| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            rgba.to_vec(),
        )
        .unwrap()
    };
    let mut document =
        UiDocument::from_fretb(include_bytes!("../../fixtures/warm_sprite.fretb"), "Hud").unwrap();
    document
        .data_mut()
        .set_system_locale(Some("ar"), fret_core::layout::Direction::Rtl);
    let focus = document
        .tree()
        .find_by_key(document.root(), "focus")
        .unwrap();
    document.set_focus(Some(focus));
    document.set_image("color.png", image([255, 0, 0, 255]));
    let resources = Arc::clone(document.resources());
    let mut ui = Ui::default();
    let id = ui.mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let mut renderer = Renderer::new(gpu.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut world = World::new();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        viewport: ViewportRect::from_extent(extent).unwrap(),
        ..view(Mat4::IDENTITY)
    });
    let mut render = |renderer: &mut Renderer, index| {
        let packet = build_render_frame_packet_for_source(
            generation,
            index,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let target = packet.target();
        let mut report = renderer
            .render_to_view(
                &world,
                &RenderInput::capture(&world, packet),
                RenderTargetView {
                    view: &color_view,
                    format,
                    extent,
                },
            )
            .unwrap();
        renderer
            .present_window(&mut world, &mut report, target)
            .unwrap();
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        readback(&gpu, &color, extent)
    };
    let warm_pixels = render(&mut renderer, 1);
    assert_eq!(ui.document(id).unwrap().tree().root_locale(), Some("ar"));
    assert_eq!(ui.document(id).unwrap().tree().focused(), Some(focus));
    let warm_key = ui.document(id).unwrap().draw_list().cache_key();
    let warm_node = ui
        .document(id)
        .unwrap()
        .tree()
        .find_by_key(ui.document(id).unwrap().root(), "warm")
        .unwrap();
    assert!(warm_pixels.as_chunks::<4>().0.contains(&[255, 0, 0, 255]));
    ui.surfaces.borrow_mut().get_mut(&id).unwrap().pending_patch = Some(UiBundlePatch {
        program: crate::test_bundle(include_bytes!("../../fixtures/blur_sprite.fretb")),
        resources: Arc::new(UiResources {
            static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
                images: BTreeMap::from([("color.png".into(), Arc::new(image([0, 255, 0, 255])))]),
                ..Default::default()
            }),
            ..Default::default()
        }),
    });
    let pixels = render(&mut renderer, 2);
    let surfaces = ui.surfaces.borrow();
    let surface = &surfaces[&id];
    let error = surface
        .reload_error
        .as_deref()
        .expect("candidate must exceed the physical blur limit");
    assert!(
        error.contains("BlurRadius") && error.contains("512"),
        "{error}"
    );
    assert!(surface.pending_patch.is_none());
    let document = &surface.document;
    assert!(Arc::ptr_eq(document.resources(), &resources));
    assert_eq!(
        document.tree().find_by_key(document.root(), "warm"),
        Some(warm_node)
    );
    assert_eq!(document.draw_list().cache_key(), warm_key);
    assert_eq!(document.tree().focused(), Some(focus));
    assert_eq!(
        document.tree().find_by_key(document.root(), "candidate"),
        None
    );
    assert_eq!(pixels, warm_pixels);
    assert_eq!(surface.work.instance_upload_bytes, 0);
    drop(surfaces);

    ui.surfaces.borrow_mut().get_mut(&id).unwrap().pending_patch = Some(UiBundlePatch {
        program: crate::test_bundle(include_bytes!("../../fixtures/warm_sprite.fretb")),
        resources: Arc::new(UiResources {
            static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
                images: BTreeMap::from([("color.png".into(), Arc::new(image([0, 255, 0, 255])))]),
                ..Default::default()
            }),
            ..Default::default()
        }),
    });
    let constructions = crate::document::CANDIDATE_CONSTRUCTIONS.get();
    let pixels = render(&mut renderer, 3);
    assert_eq!(
        crate::document::CANDIDATE_CONSTRUCTIONS.get() - constructions,
        1
    );
    let surfaces = ui.surfaces.borrow();
    let surface = &surfaces[&id];
    assert!(surface.pending_patch.is_none());
    assert!(surface.reload_error.is_none(), "{:?}", surface.reload_error);
    assert_eq!(surface.document.tree().focused(), Some(focus));
    assert!(pixels.as_chunks::<4>().0.contains(&[0, 255, 0, 255]));
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn screen_overlay_compact_multi_surface_glyph_residency() {
    render_surface_pair(true);
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn screen_overlay_submits_and_reuses_glyph_and_instance_data() {
    render_surface_pair(false);
}

#[cfg(not(target_family = "wasm"))]
fn render_surface_pair(compact: bool) {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_render_core::gpu::{RenderInput, RenderTargetView, Renderer};

    let gpu = ui_gpu();
    let window = Window {
        resolution: WindowResolution::new(320, 160).with_safe_area_insets(WindowSafeAreaInsets {
            left: 32.0,
            top: 24.0,
            right: 16.0,
            bottom: 12.0,
        }),
        ..Default::default()
    };
    let extent = Extent2d::new(320, 160).unwrap();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let color = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("Fret overlay test color"),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let color_view = color.create_view(&Default::default());
    let mut ui = Ui::default();
    let panel = ui.mount(
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap(),
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let background = ui.mount(
        UiDocument::from_fretb(
            include_bytes!("../../fixtures/overlay_background.fretb"),
            "Hud",
        )
        .unwrap(),
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    assert!(ui.set_safe_area_mode(background, UiSafeAreaMode::IgnoreInsets));
    assert!(ui.set_overlay_z_order(panel, 1));
    let mut renderer = Renderer::new(gpu.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut world = World::new();
    if compact {
        use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget};
        world.insert_resource(RenderMemoryBudget::for_preset(
            RenderBudgetPreset::CompactTbdr,
        ));
    }
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        viewport: ViewportRect::from_extent(extent).unwrap(),
        ..view(Mat4::IDENTITY)
    });

    let frames = if compact { 14 } else { 3 };
    for index in 1..=frames {
        use nara_core::MemoryPressureLevel::{Critical, Elevated};
        use nara_render_core::gpu::RenderMemoryPressure;
        use nara_render_core::gpu::{MIN_GLYPH_ATLAS_BYTES as PAGE, RenderMemoryBudget};
        match index {
            10..=13 => {
                world
                    .resource_mut::<RenderMemoryBudget>()
                    .max_total_ui_atlas_bytes = Some(match index {
                    10 => 0,
                    11 => PAGE - 1,
                    12 => PAGE,
                    _ => 8 << 20,
                });
            }
            4 => {
                world.insert_resource(RenderMemoryPressure(Elevated));
            }
            6 => {
                world.insert_resource(RenderMemoryPressure(Critical));
            }
            8 => {
                world.remove_resource::<RenderMemoryPressure>();
            }
            _ => {}
        }
        if index == 2 {
            let width = gpu.device().limits().max_texture_dimension_2d + 1;
            let image = ImageAsset::new(
                ImageExtent::new(width, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![255; width as usize * 4],
            )
            .unwrap();
            ui.document_mut(panel)
                .unwrap()
                .set_image("oversized.png", image);
        }
        let packet = build_render_frame_packet_for_source(
            generation,
            index,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let target = packet.target();
        let input = RenderInput::capture(&world, packet);
        let mut report = renderer
            .render_to_view(
                &world,
                &input,
                RenderTargetView {
                    view: &color_view,
                    format,
                    extent,
                },
            )
            .unwrap();
        renderer
            .present_window(&mut world, &mut report, target)
            .unwrap();
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        let work = ui.work(panel).unwrap();
        assert!(work.draw_calls > 0 && work.glyphs > 0);
        if (10..=12).contains(&index) {
            let share = if index == 12 { PAGE } else { 0 };
            assert_eq!(
                ui.effective_glyph_atlas_budget(panel).unwrap().max_bytes,
                share
            );
            assert_eq!(
                ui.effective_glyph_atlas_budget(background)
                    .unwrap()
                    .max_bytes,
                0
            );
            assert!(work.atlas_bytes <= share);
            if share == 0 {
                assert_eq!(
                    work.glyph_atlas_pressure,
                    crate::UiGlyphAtlasPressure::BudgetExhausted
                );
                assert!(work.has_deferred_glyphs);
                assert_eq!(work.atlas_rasterizations, 0);
            }
            let pixels = readback(&gpu, &color, extent);
            assert_eq!(
                &pixels[4 * (102 * 320 + 52)..][..4],
                &[0x38, 0xa8, 0x89, 0xff]
            );
            continue;
        }
        if index >= 13 {
            assert!(work.atlas_bytes > 0 && !work.has_deferred_glyphs);
        }
        if compact {
            for id in [panel, background] {
                assert_eq!(
                    ui.effective_glyph_atlas_budget(id).unwrap().max_bytes,
                    match index {
                        4 | 5 => 2 << 20,
                        6 | 7 => 1 << 20,
                        _ => 4 << 20,
                    }
                );
                let stats = ui.work(id).unwrap();
                assert!(stats.draw_calls > 0);
                if matches!(index, 2 | 3 | 5 | 7 | 9 | 14) {
                    assert_eq!((stats.new_buffers, stats.new_textures), (0, 0));
                }
            }
        }
        if index == 1 {
            assert!(work.instance_upload_bytes > 0 && work.atlas_upload_bytes > 0);
        } else if !matches!(index, 4 | 6 | 8 | 13) {
            assert_eq!(
                (work.instance_upload_bytes, work.atlas_upload_bytes),
                (0, 0)
            );
            assert_eq!((work.new_buffers, work.new_textures), (0, 0));
            assert!(ui.reload_error(panel).unwrap().contains("exceeds capacity"));
        }
    }
    let pixels = readback(&gpu, &color, extent);
    let pixel = |x: u32, y: u32| {
        let index = (y * extent.width + x) as usize * 4;
        &pixels[index..index + 4]
    };
    assert_eq!(pixel(4, 4), &[0x24, 0x37, 0x59, 0xff]);
    assert_eq!(pixel(52, 102), &[0x38, 0xa8, 0x89, 0xff]);
    assert_eq!(pixel(272, 120), &[0x24, 0x37, 0x59, 0xff]);
    if let Some(path) = std::env::var_os("NARA_UI_CAPTURE_PNG") {
        nara_render_host::write_rgba8_png(path, extent.width, extent.height, &pixels).unwrap();
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn readback(
    gpu: &nara_render_core::gpu::GpuContext,
    texture: &wgpu::Texture,
    extent: Extent2d,
) -> Vec<u8> {
    let row_bytes = extent.width * texture.format().block_copy_size(None).unwrap();
    let stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let device = gpu.device();
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Fret overlay readback"),
        size: u64::from(stride) * u64::from(extent.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    let submitted = gpu.queue().submit([encoder.finish()]);
    let (send, receive) = std::sync::mpsc::channel();
    buffer.map_async(wgpu::MapMode::Read, .., move |result| {
        let _ = send.send(result);
    });
    let timeout = std::time::Duration::from_secs(5);
    device
        .poll(wgpu::PollType::Wait {
            submission_index: submitted,
            timeout: Some(timeout),
        })
        .unwrap();
    receive.recv_timeout(timeout).unwrap().unwrap();
    buffer
        .get_mapped_range(..)
        .unwrap()
        .chunks_exact(stride as usize)
        .flat_map(|row| row[..row_bytes as usize].iter().copied())
        .collect()
}

fn at(center: Vec3, tested: bool) -> UiSurfaceMode {
    UiSurfaceMode::WorldSpace3d {
        transform: Mat4::from_translation(center),
        size_meters: Vec2::splat(2.0),
        resolution: Extent2d::new(100, 100).unwrap(),
        double_sided: false,
        depth_test: tested,
    }
}

#[test]
fn draw_order_uses_view_depth_then_mount_order_with_overlays_on_top() {
    let mut ui = Ui::default();
    let near = ui.mount(document(), at(Vec3::new(40.0, 0.0, -2.0), true));
    let overlay_near = ui.mount(document(), at(Vec3::new(40.0, 0.0, -3.0), false));
    let far = ui.mount(document(), at(-Vec3::Z * 6.0, true));
    let overlay_far = ui.mount(document(), at(-Vec3::Z * 5.0, false));
    let tie = ui.mount(document(), at(-Vec3::Z * 2.0, true));
    let mut order = Vec::new();
    for projection in [
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 1.0, 0.1),
        nara_core::camera::rh::proj::directx::orthographic(-50.0, 50.0, -50.0, 50.0, 10.0, 0.1),
    ] {
        OverlayKind::World.draw_order(&ui.surfaces.borrow(), Some(&view(projection)), &mut order);
        assert_eq!(
            order.iter().map(|entry| entry.ui).collect::<Vec<_>>(),
            [far, near, tie, overlay_far, overlay_near]
        );
    }
}

#[test]
fn world_draw_order_respects_visibility_and_camera_layers() {
    let mut ui = Ui::default();
    let usual = ui.mount(document(), panel(Mat4::IDENTITY));
    let private = ui.mount(document(), panel(Mat4::IDENTITY));
    let hidden = ui.mount(document(), panel(Mat4::IDENTITY));
    for (id, visible, layers) in [
        (usual, true, RenderLayers::DEFAULT),
        (private, true, RenderLayers::layer(3)),
        (hidden, false, RenderLayers::ALL),
    ] {
        let settings = crate::surface::WorldSurfaceSettings {
            visible,
            interactive: true,
            layers: Some(layers),
            #[cfg(feature = "world-ui")]
            billboard: crate::WorldUiBillboard::None,
        };
        ui.sync_world_surface(id, panel(Mat4::IDENTITY), settings);
    }
    let mut order = Vec::new();
    for (camera, expected) in [
        (RenderLayers::DEFAULT, usual),
        (RenderLayers::layer(3), private),
    ] {
        OverlayKind::World.draw_order(
            &ui.surfaces.borrow(),
            Some(&ExtractedView {
                view_layers: camera.mask(),
                ..view(Mat4::IDENTITY)
            }),
            &mut order,
        );
        assert_eq!(
            order.iter().map(|entry| entry.ui).collect::<Vec<_>>(),
            [expected]
        );
    }
}

#[test]
fn invalidating_one_window_preserves_focus_until_the_last_presentation_is_gone() {
    let mut world = World::new();
    let mut ui = Ui::default();
    let mode = panel(Mat4::IDENTITY);
    let id = ui.mount(document(), mode);
    let node = {
        let mut doc = ui.document_mut(id).unwrap();
        let node = doc.tree().children(doc.root())[0];
        doc.set_focus(Some(node));
        node
    };
    let windows = [WindowId::new(1), WindowId::new(2)];
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let image = RenderImage2d::allocate_handle().unwrap();
    for window in windows {
        let mut surfaces = ui.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&id).unwrap();
        surface.publish_world_view(
            RenderTarget::Window(window),
            stamp,
            WorldUiPresentation {
                painter_depth: 0.,
                layout_revision: surface.document.layout_revision(),
                mode,
                work: UiFrameWork::default(),
                view: view(Mat4::IDENTITY),
            },
            None,
        );
    }
    let image_view = view(Mat4::IDENTITY);
    {
        let mut surfaces = ui.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&id).unwrap();
        surface.publish_world_view(
            RenderTarget::Image(image),
            stamp,
            WorldUiPresentation {
                painter_depth: 0.,
                layout_revision: surface.document.layout_revision(),
                mode,
                work: UiFrameWork::default(),
                view: image_view,
            },
            None,
        );
    }
    let mut overlay = FretOverlay::new(&ui, OverlayKind::World);
    overlay.on_surface_invalidated(&mut world, windows[0]);
    assert_eq!(ui.document(id).unwrap().tree().focused(), Some(node));
    overlay.on_surface_invalidated(&mut world, windows[1]);
    assert_eq!(ui.document(id).unwrap().tree().focused(), None);
    assert!(
        ui.world_presentation(id, RenderTarget::Image(image), image_view.id, stamp)
            .is_some()
    );
    ui.retire_world_image(image);
    assert!(
        ui.world_presentation(id, RenderTarget::Image(image), image_view.id, stamp)
            .is_none()
    );
}

#[test]
fn presented_hooks_preserve_world_cursor_and_publish_only_current_depth_views() {
    let window = Window {
        focused: true,
        resolution: WindowResolution::new(100, 100),
        ..Default::default()
    };
    let mut world = World::new();
    let entity = world.spawn(window.clone()).id();
    let hint = WindowCursorHint::Fallback(CursorIcon::Pointer);
    world.entity_mut(entity).insert(hint);
    let mut ui = Ui::default();
    let tested = at(Vec3::Z * 0.7, true);
    let always = at(Vec3::Z * 0.4, false);
    let tested_id = ui.mount(document(), tested);
    let always_id = ui.mount(document(), always);
    let mut screen_overlay = FretOverlay::new(&ui, OverlayKind::Screen);
    let depth_view = view(Mat4::IDENTITY);
    let overlay_view = ExtractedView {
        order: 1,
        load: ViewLoadOp::Load,
        ..view(Mat4::IDENTITY)
    };
    let mut views = ExtractedViews::default();
    views.push(depth_view);
    views.push(overlay_view);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = |index| {
        build_render_frame_packet_for_source(
            generation,
            index,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap()
    };
    let mut world_overlay = FretOverlay::new(&ui, OverlayKind::World);
    for (id, mode, view) in [
        (tested_id, tested, depth_view),
        (always_id, always, overlay_view),
    ] {
        world_overlay.recorded.push(RecordedSurface {
            binding_generation: 0,
            layout_revision: ui.document(id).unwrap().layout_revision(),
            id,
            target: RenderTarget::Window(window.id),
            stamp: frame(1).presentation_stamp(),
            work: UiFrameWork::default(),
            world: Some(WorldUiPresentation {
                painter_depth: 0.,
                view,
                mode,
                work: UiFrameWork::default(),
                layout_revision: ui.document(id).unwrap().layout_revision(),
            }),
            world_input_revision: 0,
        });
    }
    let packet = frame(1);
    screen_overlay.on_presented(&mut world, &packet).unwrap();
    world_overlay.on_window_submitted(&world, &packet);
    world_overlay.on_presented(&mut world, &packet).unwrap();
    assert_eq!(world.get::<WindowCursorHint>(entity), Some(&hint));
    let stamp = frame(1).presentation_stamp();
    let panels = world.resource::<PresentedDepthPanels>();
    assert!(panels.contains(window.id, stamp, depth_view.id));
    assert!(!panels.contains(window.id, stamp, overlay_view.id));

    let other = WindowId::new(2);
    let other_stamp = frame(9).presentation_stamp();
    PresentedDepthPanels::publish(&mut world, other, other_stamp, [depth_view.id]);
    screen_overlay.on_surface_invalidated(&mut world, window.id);
    world_overlay.on_surface_invalidated(&mut world, window.id);
    assert_eq!(
        world.get::<WindowCursorHint>(entity),
        Some(&WindowCursorHint::Inherit)
    );
    let panels = world.resource::<PresentedDepthPanels>();
    assert!(!panels.contains(window.id, stamp, depth_view.id));
    assert!(panels.contains(other, other_stamp, depth_view.id));

    world.entity_mut(entity).insert(hint);
    PresentedDepthPanels::publish(&mut world, window.id, stamp, [depth_view.id]);
    screen_overlay.on_presented(&mut world, &frame(2)).unwrap();
    world_overlay.on_presented(&mut world, &frame(2)).unwrap();
    assert_eq!(
        world.get::<WindowCursorHint>(entity),
        Some(&WindowCursorHint::Inherit)
    );
    assert!(
        !world
            .resource::<PresentedDepthPanels>()
            .contains(window.id, stamp, depth_view.id)
    );
}

#[test]
fn adapted_image_publication_uses_the_physical_target_and_exact_source_generation() {
    let window = Window {
        resolution: WindowResolution::new(100, 100),
        ..Default::default()
    };
    let extent = Extent2d::new(100, 100).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let first_view = view(Mat4::IDENTITY);
    let last_view = ExtractedView {
        order: 1,
        ..view(Mat4::IDENTITY)
    };
    let mut views = ExtractedViews::default();
    views.push(first_view);
    views.push(last_view);
    let packet = || {
        build_render_frame_packet_for_source(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap()
        .with_image_target(image)
        .unwrap()
    };
    let recorded = packet();
    let other = packet();
    let target = recorded.target().logical_id();
    let mode = panel(Mat4::IDENTITY);
    let mut ui = Ui::default();
    let id = ui.mount(document(), mode);
    let mut overlay = FretOverlay::new(&ui, OverlayKind::World);
    for view in [first_view, last_view] {
        overlay.recorded.push(RecordedSurface {
            binding_generation: 0,
            layout_revision: ui.document(id).unwrap().layout_revision(),
            id,
            target,
            stamp: recorded.presentation_stamp(),
            work: UiFrameWork::default(),
            world: Some(WorldUiPresentation {
                painter_depth: 0.,
                view,
                mode,
                work: UiFrameWork::default(),
                layout_revision: ui.document(id).unwrap().layout_revision(),
            }),
            world_input_revision: 0,
        });
    }
    let world = World::new();
    overlay.on_image_submitted(&world, &other);
    assert!(
        ui.world_presentation(id, target, last_view.id, other.presentation_stamp())
            .is_none()
    );
    overlay.on_image_submitted(&world, &recorded);
    #[cfg(feature = "ui-inspect")]
    assert!(ui.surfaces.borrow()[&id].inspected_frame.is_some());
    assert!(
        ui.world_presentation(id, target, last_view.id, recorded.presentation_stamp())
            .is_some()
    );
    assert!(
        ui.world_presentation(id, target, first_view.id, recorded.presentation_stamp())
            .is_none()
    );
    assert!(
        ui.world_presentation(
            id,
            recorded.logical_target(),
            last_view.id,
            recorded.presentation_stamp()
        )
        .is_none()
    );
    assert!(
        ui.world_presentation(id, target, last_view.id, other.presentation_stamp())
            .is_none()
    );

    #[cfg(feature = "ui-inspect")]
    {
        overlay.on_image_submitted(&world, &other);
        assert!(ui.surfaces.borrow()[&id].inspected_frame.is_none());
    }
    let mut doc = ui.document_mut(id).unwrap();
    doc.prepare_surface(
        ViewportMetrics::new([100.0, 100.0]),
        mode.world_surface().unwrap().0,
        0.0,
    )
    .unwrap();
    drop(doc);
    assert!(
        ui.world_presentation(id, target, last_view.id, recorded.presentation_stamp())
            .is_none()
    );
}

#[test]
fn set_ime_honors_synthetic_window_focus_when_native_window_is_unfocused() {
    let window = Window {
        focused: false,
        resolution: WindowResolution::new(320, 200),
        ..Default::default()
    };
    let mut world = World::new();
    let entity = world
        .spawn((
            window.clone(),
            WindowImeState::default(),
            WindowImeClient::default(),
        ))
        .id();
    let desired = WindowImeState {
        enabled: true,
        candidate_rect: Some(WindowImeRect::new([12.0, 24.0], [2.0, 18.0])),
    };
    let client = WindowImeClient::allocate();

    // Without synthetic focus, an unfocused native window clears IME.
    set_ime(&mut world, window.id, (desired, client));
    assert_eq!(
        world.get::<WindowImeState>(entity),
        Some(&WindowImeState::default())
    );

    // With synthetic InputWindowEvent::Focused(true) recorded on WorldUiRoutes, IME is preserved.
    let mut routes = crate::native_ui::WorldUiRoutes::default();
    routes.record_synthetic_focus(window.id, true, false);
    world.insert_resource(routes);
    set_ime(&mut world, window.id, (desired, client));
    assert_eq!(world.get::<WindowImeState>(entity), Some(&desired));
    assert_eq!(world.get::<WindowImeClient>(entity), Some(&client));

    // A native Window.focused transition immediately resynchronizes focus.
    world
        .resource_mut::<crate::native_ui::WorldUiRoutes>()
        .record_synthetic_focus(window.id, true, true);
    world.get_mut::<Window>(entity).unwrap().focused = false;
    set_ime(&mut world, window.id, (desired, client));
    assert_eq!(
        world.get::<WindowImeState>(entity),
        Some(&WindowImeState::default())
    );
}

#[test]
fn hud_publication_tracks_successful_targets_across_failed_and_delayed_submissions() {
    use crate::{ProjectedWorldHud, UiPlugin, WorldLabel};
    use nara_render_core::{
        WorldInputMapping2d, runtime_integration::publish_presented_world_frame,
    };
    use nara_scene::spatial::{GlobalTransform, Transform};
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, nara_input::InputPlugin, UiPlugin))
        .unwrap();
    let window = Window {
        resolution: WindowResolution::new(100, 100),
        ..Default::default()
    };
    let target = RenderTarget::Window(window.id);
    let view = view(Mat4::IDENTITY);
    let mut views = ExtractedViews::default();
    views.push(view);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let packet = |index| {
        build_render_frame_packet_for_source(
            source,
            index,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap()
    };
    app.insert_resource(views.clone()).unwrap();
    let pose = |x| GlobalTransform::from_transform(Transform::from_xyz(x, 0., 0.5));
    let id = app
        .world_mut()
        .unwrap()
        .spawn((WorldLabel::new("marker"), pose(0.)))
        .id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let mut overlay = FretOverlay::new(app.world().non_send::<Ui>(), OverlayKind::Screen);
    let first = packet(1);
    let display =
        |app: &mut nara_app::App, overlay: &mut FretOverlay, packet: &RenderFramePacket| {
            let world = app.world_mut().unwrap();
            overlay.on_presented(world, packet).unwrap();
            publish_presented_world_frame(world, packet, Some(WorldInputMapping2d::identity()));
        };
    let read = |app: &nara_app::App, target, stamp| {
        app.world()
            .resource::<ProjectedWorldHud>()
            .presented_items(target, view.id, stamp)
    };
    overlay.on_window_submitted(app.world(), &first);
    assert!(read(&app, target, first.presentation_stamp()).is_none());
    display(&mut app, &mut overlay, &first);
    let old = read(&app, target, first.presentation_stamp()).unwrap();
    assert_eq!(old[0].target, target);
    app.world_mut().unwrap().entity_mut(id).insert(pose(0.5));
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let candidate = app.world().resource::<ProjectedWorldHud>().items()[0].position;
    assert_ne!(candidate, old[0].position);
    overlay.abort_frame();
    let discarded = packet(2);
    overlay.on_window_submitted(app.world(), &discarded);
    overlay.on_window_discarded(window.id, discarded.presentation_stamp());
    assert_eq!(read(&app, target, first.presentation_stamp()).unwrap(), old);
    assert!(read(&app, target, discarded.presentation_stamp()).is_none());
    let delayed = packet(3);
    overlay.on_window_submitted(app.world(), &delayed);
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(100, 100).unwrap(),
    )
    .unwrap();
    let adapted = packet(4).with_image_target(image).unwrap();
    overlay.on_image_submitted(app.world(), &adapted);
    let physical = RenderTarget::Image(image.image());
    assert_eq!(
        read(&app, physical, adapted.presentation_stamp()).unwrap()[0].target,
        physical
    );
    assert_eq!(read(&app, target, first.presentation_stamp()).unwrap(), old);
    app.world_mut().unwrap().despawn(id);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    display(&mut app, &mut overlay, &delayed);
    assert_eq!(
        read(&app, target, delayed.presentation_stamp()).unwrap()[0].position,
        candidate
    );
    assert!(read(&app, target, first.presentation_stamp()).is_none());
    let empty = packet(5);
    overlay.on_window_submitted(app.world(), &empty);
    display(&mut app, &mut overlay, &empty);
    assert!(
        read(&app, target, empty.presentation_stamp())
            .unwrap()
            .is_empty()
    );
    overlay.on_surface_invalidated(app.world_mut().unwrap(), window.id);
    assert!(read(&app, target, empty.presentation_stamp()).is_none());
    overlay.on_image_invalidated(app.world(), image.image(), Some(first.presentation_stamp()));
    assert!(read(&app, physical, adapted.presentation_stamp()).is_some());
    overlay.on_image_invalidated(app.world(), image.image(), None);
    assert!(read(&app, physical, adapted.presentation_stamp()).is_none());
}

#[cfg(feature = "ui-inspect")]
#[test]
fn inspection_retires_replaced_images_and_detached_overlays() {
    use nara_render_core::RenderImageTargets;
    let mut ui = Ui::default();
    let image = RenderImage2d::allocate_handle().unwrap();
    let packet = RenderImagePacket::new(image, Extent2d::new(100, 100).unwrap()).unwrap();
    let mut targets = RenderImageTargets::default();
    targets.insert(packet);
    let id = ui.mount(document(), panel(Mat4::IDENTITY));
    let mut overlay = FretOverlay::new(&ui, OverlayKind::World);
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 42,
        submission_id: None,
    };
    ui.overlays_installed.set(true);
    let publish = |ui: &Ui, targets: &RenderImageTargets| {
        let mut surfaces = ui.surfaces.borrow_mut();
        let s = surfaces.get_mut(&id).unwrap();
        s.world.interactive = false;
        s.inspected_frame = Some(crate::surface::InspectedFrame {
            target: RenderTarget::Image(image),
            stamp,
            layout_revision: s.document.layout_revision(),
            registration: targets.registration(packet),
        });
        assert_eq!(s.inspection_geometry().0, Some(42));
    };
    let retired = |ui: &Ui| {
        assert_eq!(
            ui.surfaces.borrow()[&id].inspection_geometry(),
            (None, true)
        )
    };
    publish(&ui, &targets);
    targets.remove(image);
    retired(&ui);
    ui.retire_expired_world_images();
    assert!(ui.surfaces.borrow()[&id].inspected_frame.is_none());
    targets.insert(packet);
    publish(&ui, &targets);
    ui.retire_world_image(image);
    retired(&ui);
    publish(&ui, &targets);
    ui.surfaces
        .borrow_mut()
        .get_mut(&id)
        .unwrap()
        .invalidate_world_input();
    retired(&ui);
    publish(&ui, &targets);
    overlay.on_surface_detached(&mut World::new());
    retired(&ui);
}

#[test]
fn world_ime_resize_preserves_only_the_live_client_and_refreshes_candidate() {
    use fret_core::{FocusMode, InputEvent};
    let mut ui = Ui::default();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    doc.focus_tree()
        .node_mut(node)
        .unwrap()
        .edit_style(|s| s.focus_mode = FocusMode::All)
        .unwrap();
    doc.focus_tree()
        .set_text_input(node, Some(Default::default()));
    doc.prepare(ViewportMetrics::new([100., 100.]), 1., 0.)
        .unwrap();
    let root = doc.root();
    assert!(doc.focus_tree().set_focus_in(root, node));
    doc.focus_tree().set_text_editing(node, true);
    doc.dispatch(InputEvent::ImePreedit {
        text: "秘密_IME_SENTINEL".into(),
        selection_utf16: None,
    });
    let mode = panel(Mat4::from_translation(Vec3::Z * 0.5));
    let id = ui.mount(doc, mode);
    let window = Window {
        focused: true,
        resolution: WindowResolution::new(100, 100),
        ..Default::default()
    };
    let mut world = World::new();
    let entity = world
        .spawn((
            window.clone(),
            WindowImeState::default(),
            WindowImeClient::default(),
        ))
        .id();
    let mut overlay = FretOverlay::new(&ui, OverlayKind::World);
    let target = RenderTarget::Window(window.id);
    let view = view(Mat4::IDENTITY);
    let mut views = ExtractedViews::default();
    views.push(view);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut owner = None;
    for (frame, scale) in [1., 1.5, 2.].into_iter().enumerate() {
        let packet = build_render_frame_packet_for_source(
            source,
            frame as u64 + 1,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let stamp = packet.presentation_stamp();
        let mut surfaces = ui.surfaces.borrow_mut();
        let s = surfaces.get_mut(&id).unwrap();
        s.world_focus = Some((window.id, view.id));
        let layout_revision = s.document.settled_layout_revision();
        overlay.pending.insert(
            (window.id, stamp),
            vec![RecordedSurface {
                binding_generation: 0,
                id,
                target,
                stamp,
                work: Default::default(),
                world: Some(WorldUiPresentation {
                    view,
                    mode,
                    layout_revision,
                    work: Default::default(),
                    painter_depth: 1.,
                }),
                world_input_revision: s.world_input_revision,
                layout_revision,
            }],
        );
        drop(surfaces);
        overlay.on_presented(&mut world, &packet).unwrap();
        let client = *world.get::<WindowImeClient>(entity).unwrap();
        assert_ne!(client, WindowImeClient::default());
        assert_eq!(*owner.get_or_insert(client), client);
        let before = world
            .get::<WindowImeState>(entity)
            .unwrap()
            .candidate_rect
            .unwrap();
        let scaled = window_ime(
            &mut ui.surfaces.borrow_mut(),
            window.id,
            Some(stamp),
            scale,
            client,
            None,
            (nara_input::InputSeatId::PRIMARY, None),
        )
        .unwrap()
        .0
        .candidate_rect
        .unwrap();
        assert!((scaled.position[0] * scale - before.position[0]).abs() < 0.001);
        overlay.on_surface_invalidated(&mut world, window.id);
        let ime = *world.get::<WindowImeState>(entity).unwrap();
        assert!(ime.enabled && ime.candidate_rect.is_none());
        assert_eq!(
            window_ime(
                &mut ui.surfaces.borrow_mut(),
                window.id,
                None,
                scale,
                client,
                None,
                (nara_input::InputSeatId::PRIMARY, None),
            ),
            Some((ime, client))
        );
        assert!(
            window_ime(
                &mut ui.surfaces.borrow_mut(),
                window.id,
                None,
                scale,
                WindowImeClient::allocate(),
                None,
                (nara_input::InputSeatId::PRIMARY, None),
            )
            .is_none()
        );
        let snapshot = ui.causal_snapshot();
        assert!(
            snapshot.ime.enabled
                && snapshot.ime.client_current
                && snapshot.ime.composing
                && !snapshot.ime.candidate_valid
        );
        assert!(!snapshot.presentation.geometry_valid);
        assert!(!format!("{snapshot:?}").contains("IME_SENTINEL"));
    }
    ui.document_mut(id)
        .unwrap()
        .dispatch(InputEvent::WindowFocus(false));
    assert!(
        window_ime(
            &mut ui.surfaces.borrow_mut(),
            window.id,
            None,
            1.,
            owner.unwrap(),
            None,
            (nara_input::InputSeatId::PRIMARY, None),
        )
        .is_none()
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn windowed_collection_readback() {
    use nara_render_core::gpu::{RenderInput, RenderTargetView, Renderer};
    let gpu = ui_gpu();
    let window = Window {
        resolution: WindowResolution::new(320, 160),
        ..Default::default()
    };
    let extent = Extent2d::new(320, 160).unwrap();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let color = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("Fret overlay test color"),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let color_view = color.create_view(&Default::default());
    let mut ui = Ui::default();

    let mut doc = UiDocument::from_fretb(
        include_bytes!("../../fixtures/overlay_background.fretb"),
        "Hud",
    )
    .unwrap();
    doc.prepare(ViewportMetrics::new([320., 160.]), 1., 0.)
        .unwrap();
    let source = crate::IndexedCollectionSource::new((0..10_000).map(|i| (i, i))).unwrap();
    let mut list = doc
        .attach_collection(
            doc.root(),
            crate::CollectionConfig {
                lanes: 2,
                text_color: fret_render::Color::WHITE,
                padding: 10.,
                ..Default::default()
            },
        )
        .unwrap();
    list.project(&mut doc, &source, 3710. * 40., |_, n| format!("Item {n}"))
        .unwrap();
    ui.mount_overlay(doc);
    let mut renderer = Renderer::new(gpu.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let world = World::new();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        viewport: ViewportRect::from_extent(extent).unwrap(),
        ..view(Mat4::IDENTITY)
    });

    let index = 1;
    let packet = build_render_frame_packet_for_source(
        generation,
        index,
        Some(window.id),
        [&window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(&world, packet);
    renderer
        .render_to_view(
            &world,
            &input,
            RenderTargetView {
                view: &color_view,
                format,
                extent,
            },
        )
        .unwrap();
    gpu.device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    renderer.check_errors().unwrap();
    let pixels = readback(&gpu, &color, extent);
    if let Some(path) = std::env::var_os("NARA_UI_CAPTURE_PNG") {
        nara_render_host::write_rgba8_png(path, extent.width, extent.height, &pixels).unwrap();
    }
    for band in pixels.as_chunks::<{ 320 * 40 * 4 }>().0 {
        assert!(band.as_chunks::<4>().0.iter().any(|px| px[0] > 100));
    }
}

#[test]
fn screen_confirmation_uses_the_recorded_layout_even_after_mutation() {
    let window = Window {
        focused: true,
        resolution: WindowResolution::new(100, 100),
        ..Default::default()
    };
    use fret_core::{FocusMode, InputEvent};
    let mut ui = Ui::default();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    doc.focus_tree()
        .node_mut(node)
        .unwrap()
        .edit_style(|s| s.focus_mode = FocusMode::All)
        .unwrap();
    doc.focus_tree()
        .set_text_input(node, Some(Default::default()));
    doc.prepare(ViewportMetrics::new([100., 100.]), 1., 0.)
        .unwrap();
    let root = doc.root();
    assert!(doc.focus_tree().set_focus_in(root, node));
    doc.focus_tree().set_text_editing(node, true);
    doc.dispatch(InputEvent::ImePreedit {
        text: "秘密_IME_SENTINEL".into(),
        selection_utf16: None,
    });
    let recorded = doc.settled_layout_revision();
    let id = ui.mount_overlay(doc);
    let mut overlay = FretOverlay::new(&ui, OverlayKind::Screen);
    let mut views = ExtractedViews::default();
    views.push(view(Mat4::IDENTITY));
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        4,
        Some(window.id),
        [&window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    let stamp = packet.presentation_stamp();
    overlay.pending.insert(
        (window.id, stamp),
        vec![RecordedSurface {
            binding_generation: 0,
            layout_revision: recorded,
            id,
            target: RenderTarget::Window(window.id),
            stamp,
            work: Default::default(),
            world: None,
            world_input_revision: ui.surfaces.borrow()[&id].world_input_revision,
        }],
    );
    ui.document_mut(id)
        .unwrap()
        .prepare(
            fret_core::layout::ViewportMetrics::new([220., 120.]),
            1.,
            0.,
        )
        .unwrap();
    assert_ne!(ui.document(id).unwrap().layout_revision(), recorded);
    overlay.on_presented(&mut World::new(), &packet).unwrap();
    let snapshot = ui.causal_snapshot();
    assert!(ui.presentation(id).is_none());
    assert!(ui.surfaces.borrow()[&id].screen_receipt.is_none());
    assert_eq!(snapshot.presentation.layout_revision, recorded);
    assert!(!snapshot.presentation.geometry_valid);
    let (intent, client) = window_ime(
        &mut ui.surfaces.borrow_mut(),
        window.id,
        Some(stamp),
        1.,
        WindowImeClient::default(),
        None,
        (nara_input::InputSeatId::PRIMARY, None),
    )
    .unwrap();
    assert!(intent.enabled && intent.candidate_rect.is_none());
    let layout = ui.document(id).unwrap().settled_layout_revision();
    let next = build_render_frame_packet_for_source(
        stamp.source_generation,
        5,
        Some(window.id),
        [&window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    let stamp = next.presentation_stamp();
    overlay.pending.insert(
        (window.id, stamp),
        vec![RecordedSurface {
            binding_generation: 0,
            layout_revision: layout,
            id,
            target: RenderTarget::Window(window.id),
            stamp,
            work: Default::default(),
            world: None,
            world_input_revision: ui.surfaces.borrow()[&id].world_input_revision,
        }],
    );
    overlay.on_presented(&mut World::new(), &next).unwrap();
    let (intent, owner) = window_ime(
        &mut ui.surfaces.borrow_mut(),
        window.id,
        Some(stamp),
        1.,
        client,
        None,
        (nara_input::InputSeatId::PRIMARY, None),
    )
    .unwrap();
    assert_eq!(owner, client);
    assert!(intent.enabled && intent.candidate_rect.is_some());
}

#[test]
fn frame_reads_exclude_hidden_and_layer_filtered_world_panels() {
    let mut ui = Ui::default();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut doc = document();
    doc.set_frame_image("color.png", image);
    let id = ui.mount(doc, panel(Mat4::IDENTITY));
    let pass = FretOverlay::new(&ui, OverlayKind::World);
    let window = Window {
        resolution: WindowResolution::new(100, 100),
        ..Default::default()
    };
    let mut views = ExtractedViews::default();
    views.push(view(Mat4::IDENTITY));
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        Some(window.id),
        [&window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    for (visible, layers, expected) in [
        (false, RenderLayers::ALL, 0),
        (true, RenderLayers::layer(4), 0),
        (true, RenderLayers::DEFAULT, 1),
    ] {
        {
            let mut surfaces = ui.surfaces.borrow_mut();
            let surface = surfaces.get_mut(&id).unwrap();
            surface.world.visible = visible;
            surface.world.layers = Some(layers);
        }
        let mut reads = vec![];
        pass.frame_image_reads(&World::new(), &packet, &mut |h| reads.push(h))
            .unwrap();
        assert_eq!(reads, vec![image; expected]);
    }
    let mut flat = view(Mat4::IDENTITY);
    flat.mapping =
        nara_render_core::ViewMapping2d::orthographic(Mat3::IDENTITY, 100.0, flat.viewport)
            .unwrap()
            .into();
    let mut views = ExtractedViews::default();
    views.push(flat);
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Some(window.id),
        [&window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    pass.frame_image_reads(&World::new(), &packet, &mut |_| {
        panic!("2D camera read a world panel")
    })
    .unwrap();
}

#[test]
fn mounted_surfaces_share_the_atlas_limit_in_priority_order() {
    use nara_core::MemoryPressureLevel::*;
    use nara_render_core::gpu::{RenderBudgetPreset::*, RenderMemoryBudget, RenderPassRegistry};
    let screen = UiSurfaceMode::ScreenOverlay {
        target: RenderTarget::PrimaryWindow,
    };
    for count in [1, 2, 4] {
        let mut ui = Ui::default();
        let ids: Vec<_> = [
            panel(Mat4::IDENTITY),
            screen,
            UiSurfaceMode::Offscreen(nara_render_core::RenderImage2d::allocate_handle().unwrap()),
            screen,
        ]
        .into_iter()
        .take(count)
        .map(|mode| {
            ui.mount(
                UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud")
                    .unwrap(),
                mode,
            )
        })
        .collect();
        let mut pass = RenderPassRegistry::default();
        ui.install_overlays(&mut pass).unwrap();
        for preset in [CompactTbdr, BalancedUma, Desktop] {
            let cap = RenderMemoryBudget::for_preset(preset)
                .max_total_ui_atlas_bytes
                .unwrap();
            for (pressure, divisor) in [(Nominal, 1), (Elevated, 2), (Critical, 4), (Nominal, 1)] {
                pass.apply_overlay_budget(Some(cap), pressure);
                for &id in &ids {
                    let budget = ui.effective_glyph_atlas_budget(id).unwrap();
                    assert_eq!(budget.max_bytes, cap / divisor / count as u64);
                    assert!(budget.max_pages > 0);
                }
            }
        }
        pass.apply_overlay_budget(None, Nominal);
        assert_eq!(
            ui.effective_glyph_atlas_budget(ids[0]),
            Some(crate::GlyphAtlasBudget::default())
        );
        if count == 4 {
            pass.apply_overlay_budget(Some(4001), Nominal);
            assert_eq!(
                ids.iter()
                    .map(|&id| ui.effective_glyph_atlas_budget(id).unwrap().max_bytes)
                    .collect::<Vec<_>>(),
                [1000, 1001, 1000, 1000]
            );
        }
        let mut settings = crate::UiTextRenderSettings::default();
        settings.atlas_budget.max_bytes = 1024;
        settings.atlas_budget.max_pages = 1;
        ui.set_text_render_settings(ids[0], settings);
        pass.apply_overlay_budget(Some(8 << 20), Nominal);
        assert_eq!(
            ui.effective_glyph_atlas_budget(ids[0]),
            Some(settings.atlas_budget)
        );
        pass.apply_overlay_budget(Some(0), Critical);
        assert_eq!(
            ui.effective_glyph_atlas_budget(ids[0]).unwrap().max_bytes,
            0
        );
    }
}

#[test]
fn duplicate_atlas_owner_is_rejected_before_and_after_mount() {
    use nara_render_core::{
        ViewDimension,
        gpu::RenderPassRegistry,
        graph::{GraphError, PassId},
    };
    let mut ui = Ui::default();
    let mut registry = RenderPassRegistry::default();
    let primary = PassId("primary");
    let duplicate = PassId("duplicate");
    let owner = ui.screen_overlay_pass().atlas_owner().unwrap();
    let conflict = GraphError::AtlasOwnerConflict {
        owner,
        existing: primary,
        incoming: duplicate,
    };
    registry
        .register_overlay(primary, ui.screen_overlay_pass())
        .unwrap();
    assert_eq!(
        registry.register_overlay(duplicate, ui.screen_overlay_pass()),
        Err(conflict.clone())
    );
    ui.mount_overlay(
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap(),
    );
    assert_eq!(
        registry.register_view_overlay(ViewDimension::ThreeD, duplicate, ui.screen_overlay_pass()),
        Err(conflict.clone())
    );
    for view in [false, true] {
        let mut pending = RenderPassRegistry::default();
        if view {
            pending
                .register_view_overlay(ViewDimension::ThreeD, duplicate, ui.screen_overlay_pass())
                .unwrap();
            assert!(
                matches!(pending.register_view_overlay(ViewDimension::ThreeD, primary, ui.screen_overlay_pass()), Err(GraphError::AtlasOwnerConflict {existing, incoming, ..}) if existing == duplicate && incoming == primary)
            );
        } else {
            pending
                .register_overlay(duplicate, ui.screen_overlay_pass())
                .unwrap();
        }
        assert!(
            matches!(registry.append(&mut pending), Err(WgpuRenderError::Graph(error)) if error == conflict)
        );
        assert_eq!(registry.overlay_ids().collect::<Vec<_>>(), [primary]);
        assert!(
            if view {
                pending.remove_view_overlay(duplicate)
            } else {
                pending.remove_overlay(duplicate)
            }
            .is_some()
        );
    }
    registry.remove_overlay(PassId("primary")).unwrap();
    registry
        .register_overlay(PassId("replacement"), ui.screen_overlay_pass())
        .unwrap();
}

#[test]
fn atlas_budget_is_global_across_tables_and_preserves_screen_priority() {
    use nara_render_core::{
        gpu::{MIN_GLYPH_ATLAS_BYTES as PAGE, RenderPassRegistry},
        graph::PassId,
    };
    let mut world_ui = Ui::default();
    let mut screen_ui = Ui::default();
    let doc = || {
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap()
    };
    let world = world_ui.mount(doc(), panel(Mat4::IDENTITY));
    let screen = screen_ui.mount_overlay(doc());
    let mut registry = RenderPassRegistry::default();
    world_ui.install_overlays(&mut registry).unwrap();
    registry
        .register_overlay(PassId("second.ui"), screen_ui.screen_overlay_pass())
        .unwrap();
    let budgets = || {
        [
            world_ui
                .effective_glyph_atlas_budget(world)
                .unwrap()
                .max_bytes,
            screen_ui
                .effective_glyph_atlas_budget(screen)
                .unwrap()
                .max_bytes,
        ]
    };
    registry.apply_overlay_budget(Some(PAGE), Default::default());
    assert_eq!(budgets(), [0, PAGE]);
    registry.apply_overlay_budget(Some(2 * PAGE + 1), Default::default());
    assert_eq!(budgets(), [PAGE, PAGE + 1]);
    registry.apply_overlay_budget(Some(2 * PAGE), nara_core::MemoryPressureLevel::Critical);
    assert_eq!(budgets(), [0, 0]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn screen_overlay_default_budget_and_explicit_unlimited_are_distinct() {
    use nara_render_core::gpu::{RenderMemoryBudget, Renderer};
    let mut renderer = Renderer::new(ui_gpu());
    let mut ui = Ui::default();
    let mut settings = ui.default_text_render_settings();
    settings.atlas_budget.max_bytes = 128 << 20;
    ui.set_default_text_render_settings(settings);
    let id = ui.mount_overlay(
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap(),
    );
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let mut world = World::new();
    renderer.sync_memory_pressure(&world, false);
    assert_eq!(
        Some(ui.effective_glyph_atlas_budget(id).unwrap().max_bytes),
        RenderMemoryBudget::for_target().max_total_ui_atlas_bytes
    );
    world.insert_resource(RenderMemoryBudget {
        max_total_ui_atlas_bytes: None,
        ..Default::default()
    });
    renderer.sync_memory_pressure(&world, false);
    assert_eq!(
        ui.effective_glyph_atlas_budget(id).unwrap(),
        settings.atlas_budget
    );
}

#[test]
fn rotating_frame_bindings_preserves_static_validation() {
    let mut doc = document();
    let initial = doc.resources().clone();
    for _ in 0..128 {
        let previous = doc.resources().clone();
        let handle = RenderImage2d::allocate_handle().unwrap();
        doc.set_frame_image("color.png", handle);
        let next = doc.resources();
        assert!(initial.same_static_resources(next));
        assert!(std::sync::Arc::ptr_eq(
            &initial.static_resources,
            &next.static_resources
        ));
        assert!(!std::sync::Arc::ptr_eq(
            &previous.frame_version,
            &next.frame_version
        ));
        assert_eq!(doc.frame_image("color.png"), Some(handle));
    }
}

#[test]
fn captured_window_layout_tracks_source_dpi_and_insets_without_presenting() {
    let mut world = World::new();
    let mut resolution = WindowResolution::new(320, 160);
    resolution.scale_factor = 2.;
    resolution.safe_area_insets = WindowSafeAreaInsets::new(16., 12., 0., 0.).unwrap();
    let id = WindowId::new(42);
    let entity = world
        .spawn(Window {
            id,
            resolution,
            ..Default::default()
        })
        .id();
    world.spawn(Window::default());
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        target: RenderTarget::Window(id),
        ..view(Mat4::IDENTITY)
    });
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(320, 160).unwrap(),
    )
    .unwrap();
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        None,
        [world.get::<Window>(entity).unwrap()],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap();
    let captured = packet.with_image_target(image).unwrap();
    assert!(captured.presentation_window().is_none());
    let mut overlay = FretOverlay::new(&Ui::default(), OverlayKind::Screen);
    overlay.prepare(&world, &captured);
    assert_eq!(overlay.layout_resolution(&captured), Some(resolution));
    world
        .get_mut::<Window>(entity)
        .unwrap()
        .resolution
        .scale_factor = 1.5;
    overlay.prepare(&world, &captured);
    assert_eq!(
        overlay.layout_resolution(&captured).unwrap().scale_factor,
        1.5
    );
    assert_eq!(overlay.layout_resolution(&packet), Some(resolution));
    world.despawn(entity);
    overlay.prepare(&world, &captured);
    assert_eq!(overlay.layout_resolution(&captured), None);
}

#[test]
fn projected_ime_rejects_overflow_after_viewport_scaling() {
    let view = view(Mat4::IDENTITY);
    let mode = panel(Mat4::from_translation(Vec3::Z * 0.5));
    let rect = fret_render::Rect::new(20., 20., 5., 5.);
    assert!(ime::project_ime_rect(&view, mode, rect, 1.).is_some());
    assert!(ime::project_ime_rect(&view, mode, rect, f32::MIN_POSITIVE).is_none());
}

fn focusable_panel_doc(text_input: bool) -> (UiDocument, fret_core::NodeId) {
    use fret_core::FocusMode;
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    doc.focus_tree()
        .node_mut(node)
        .unwrap()
        .edit_style(|s| s.focus_mode = FocusMode::All)
        .unwrap();
    if text_input {
        doc.focus_tree()
            .set_text_input(node, Some(Default::default()));
    }
    doc.prepare(ViewportMetrics::new([100., 100.]), 1., 0.)
        .unwrap();
    let root = doc.root();
    assert!(doc.focus_tree().set_focus_in(root, node));
    if text_input {
        doc.focus_tree().set_text_editing(node, true);
    }
    (doc, node)
}

#[test]
fn window_ime_enforces_menu_scope_modal_admission_and_tracks_composing() {
    use crate::{FocusKey, MenuFocusCoordinator, MenuFocusScope, MenuScopeId, UiPlugin};
    use fret_core::{InputEvent, Utf16Range};
    use nara_app::App;
    use nara_ecs::bevy_ecs::system::SystemState;
    use nara_input::{ActionContext, InputPlugin, InputSeatId};

    let mut app = App::new();
    app.add_plugins((nara_asset::AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let window_id = WindowId::PRIMARY;

    let (bg_doc, _) = focusable_panel_doc(true);
    let (modal_doc, modal_node) = focusable_panel_doc(false);
    let (bg_id, modal_id) = {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let bg = ui.mount_overlay(bg_doc);
        let modal = ui.mount_overlay(modal_doc);
        assert!(ui.set_overlay_z_order(bg, 10));
        assert!(ui.set_overlay_z_order(modal, -5));
        let mut surfaces = ui.surfaces.borrow_mut();
        surfaces.get_mut(&bg).unwrap().screen_owner = Some(window_id);
        surfaces.get_mut(&modal).unwrap().screen_owner = Some(window_id);
        (bg, modal)
    };

    // Without a modal menu scope, the background text input owns IME.
    let bg_client = {
        let world = app.world();
        let ui = world.non_send::<Ui>();
        let menus = world.get_resource::<crate::navigation::MenuScopes>();
        let (state, client) = window_ime(
            &mut ui.surfaces.borrow_mut(),
            window_id,
            None,
            1.0,
            WindowImeClient::default(),
            menus,
            (InputSeatId::PRIMARY, None),
        )
        .expect("background text input must enable IME before modal opens");
        assert!(state.enabled);
        assert_eq!(ui.surfaces.borrow()[&bg_id].ime_client.unwrap().2, client);
        client
    };

    // Opening a modal MenuFocusScope on a non-text overlay must suppress background IME.
    {
        let world = app.world_mut().unwrap();
        let mut coordinator = SystemState::<MenuFocusCoordinator>::new(world);
        coordinator
            .get_mut(world)
            .unwrap()
            .open(MenuFocusScope {
                id: MenuScopeId(91),
                window: window_id,
                seat: InputSeatId::PRIMARY,
                surface: modal_id,
                priority: 300,
                context: ActionContext::navigation(),
                modal: true,
                initial_focus: FocusKey {
                    scope: "modal".into(),
                    item: "panel".into(),
                },
                return_focus: None,
            })
            .unwrap();
    }
    {
        let world = app.world();
        let ui = world.non_send::<Ui>();
        let menus = world.get_resource::<crate::navigation::MenuScopes>();
        assert!(
            window_ime(
                &mut ui.surfaces.borrow_mut(),
                window_id,
                None,
                1.0,
                bg_client,
                menus,
                (InputSeatId::PRIMARY, None),
            )
            .is_none(),
            "modal MenuFocusScope focusing a non-text control must suppress background IME"
        );
        assert!(ui.surfaces.borrow()[&bg_id].ime_client.is_none());
    }

    // When the modal focuses its own TextInput (even at lower overlay_z_order than bg),
    // window_ime must select the modal and report its live composing state truthfully.
    {
        let world = app.world();
        let ui = world.non_send::<Ui>();
        let mut surfaces = ui.surfaces.borrow_mut();
        let modal_doc = &mut surfaces.get_mut(&modal_id).unwrap().document;
        modal_doc
            .focus_tree()
            .set_text_input(modal_node, Some(Default::default()));
        let root = modal_doc.root();
        assert!(modal_doc.focus_tree().set_focus_in(root, modal_node));
        modal_doc.focus_tree().set_text_editing(modal_node, true);
        modal_doc.dispatch(InputEvent::ImePreedit {
            text: "ni".into(),
            selection_utf16: Some(Utf16Range::new(0, 2)),
        });
        let menus = world.get_resource::<crate::navigation::MenuScopes>();
        let (state, modal_client) = window_ime(
            &mut surfaces,
            window_id,
            None,
            1.0,
            WindowImeClient::default(),
            menus,
            (InputSeatId::PRIMARY, None),
        )
        .expect("modal text input must own IME even at lower overlay order");
        assert!(state.enabled);
        assert_eq!(surfaces[&modal_id].ime_client.unwrap().2, modal_client);
        assert!(surfaces[&bg_id].ime_client.is_none());
        assert!(surfaces[&modal_id].document.inner.observation.ime.composing);

        surfaces
            .get_mut(&modal_id)
            .unwrap()
            .document
            .dispatch(InputEvent::ImePreedit {
                text: "".into(),
                selection_utf16: None,
            });
        let (_, still_modal) = window_ime(
            &mut surfaces,
            window_id,
            None,
            1.0,
            modal_client,
            menus,
            (InputSeatId::PRIMARY, None),
        )
        .unwrap();
        assert_eq!(still_modal, modal_client);
        assert!(!surfaces[&modal_id].document.inner.observation.ime.composing);
    }
}

#[test]
fn window_ime_does_not_let_non_text_focus_starve_sibling_text_input() {
    use nara_input::InputSeatId;

    let window_id = WindowId::PRIMARY;

    // Case 1: Higher-order non-modal ScreenOverlay focusing a non-text control must not
    // starve a lower-order ScreenOverlay focusing a TextInput.
    {
        let mut ui = Ui::default();
        let (text_doc, _) = focusable_panel_doc(true);
        let (button_doc, _) = focusable_panel_doc(false);
        let text_id = ui.mount_overlay(text_doc);
        let button_id = ui.mount_overlay(button_doc);
        assert!(ui.set_overlay_z_order(text_id, 0));
        assert!(ui.set_overlay_z_order(button_id, 20));
        let mut surfaces = ui.surfaces.borrow_mut();
        surfaces.get_mut(&text_id).unwrap().screen_owner = Some(window_id);
        surfaces.get_mut(&button_id).unwrap().screen_owner = Some(window_id);

        let (state, client) = window_ime(
            &mut surfaces,
            window_id,
            None,
            1.0,
            WindowImeClient::default(),
            None,
            (InputSeatId::PRIMARY, None),
        )
        .expect("non-text ScreenOverlay focus must not starve sibling TextInput");
        assert!(state.enabled);
        assert_eq!(surfaces[&text_id].ime_client.unwrap().2, client);
        assert!(surfaces[&button_id].ime_client.is_none());
    }

    // Case 2: Presented WorldSpace3d panel focusing a non-text control must not starve a
    // ScreenOverlay focusing a TextInput.
    {
        let mut ui = Ui::default();
        let (text_doc, _) = focusable_panel_doc(true);
        let (world_btn_doc, _) = focusable_panel_doc(false);
        let screen_id = ui.mount_overlay(text_doc);
        let world_mode = panel(Mat4::from_translation(-2.0 * Vec3::Z));
        let world_id = ui.mount(world_btn_doc, world_mode);
        let view = view(Mat4::IDENTITY);
        let stamp = RenderPresentationStamp {
            source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame_index: 1,
            submission_id: None,
        };
        let mut surfaces = ui.surfaces.borrow_mut();
        surfaces.get_mut(&screen_id).unwrap().screen_owner = Some(window_id);
        let world_surface = surfaces.get_mut(&world_id).unwrap();
        let layout_revision = world_surface.document.settled_layout_revision();
        world_surface.world_focus = Some((window_id, view.id));
        world_surface.publish_world_view(
            RenderTarget::Window(window_id),
            stamp,
            WorldUiPresentation {
                view,
                mode: world_mode,
                layout_revision,
                work: Default::default(),
                painter_depth: 1.0,
            },
            None,
        );

        let (state, client) = window_ime(
            &mut surfaces,
            window_id,
            Some(stamp),
            1.0,
            WindowImeClient::default(),
            None,
            (InputSeatId::PRIMARY, None),
        )
        .expect("non-text WorldSpace3d focus must not starve ScreenOverlay TextInput");
        assert!(state.enabled);
        assert_eq!(surfaces[&screen_id].ime_client.unwrap().2, client);
        assert!(surfaces[&world_id].ime_client.is_none());
    }
}

#[test]
fn surface_detach_and_unfocused_presentation_clear_ime_client_and_observation() {
    use fret_core::{InputEvent, Utf16Range};

    let mut views = ExtractedViews::default();
    views.push(view(Mat4::IDENTITY));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let make_packet = |window: &Window, index: u64| {
        build_render_frame_packet_for_source(
            source,
            index,
            Some(window.id),
            [window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap()
    };

    // Case 1: on_surface_detached clears surface.ime_client, observation.ime, and window IME.
    {
        let window = Window {
            focused: true,
            resolution: WindowResolution::new(100, 100),
            ..Default::default()
        };
        let mut world = World::new();
        let entity = world
            .spawn((
                window.clone(),
                WindowImeState::default(),
                WindowImeClient::default(),
            ))
            .id();
        let mut ui = Ui::default();
        let (mut doc, _) = focusable_panel_doc(true);
        doc.dispatch(InputEvent::ImePreedit {
            text: "ni".into(),
            selection_utf16: Some(Utf16Range::new(0, 2)),
        });
        let layout_revision = doc.settled_layout_revision();
        let id = ui.mount_overlay(doc);
        let mut overlay = FretOverlay::new(&ui, OverlayKind::Screen);
        let packet = make_packet(&window, 1);
        let stamp = packet.presentation_stamp();
        overlay.pending.insert(
            (window.id, stamp),
            vec![RecordedSurface {
                binding_generation: 0,
                layout_revision,
                id,
                target: RenderTarget::Window(window.id),
                stamp,
                work: Default::default(),
                world: None,
                world_input_revision: 0,
            }],
        );
        overlay.on_presented(&mut world, &packet).unwrap();
        {
            let surfaces = ui.surfaces.borrow();
            let obs = surfaces[&id].document.inner.observation.ime;
            assert!(surfaces[&id].ime_client.is_some());
            assert!(obs.client_current && obs.composing && obs.enabled);
        }

        overlay.on_surface_detached(&mut world);
        {
            let surfaces = ui.surfaces.borrow();
            let obs = surfaces[&id].document.inner.observation.ime;
            assert!(surfaces[&id].ime_client.is_none());
            assert!(!obs.client_current && !obs.composing && !obs.enabled);
        }
        assert_eq!(
            *world.get::<WindowImeState>(entity).unwrap(),
            WindowImeState::default()
        );
        assert_eq!(
            *world.get::<WindowImeClient>(entity).unwrap(),
            WindowImeClient::default()
        );
    }

    // Case 2: Unfocused on_presented never populates observation.ime and clears any prior client.
    {
        let mut window = Window {
            focused: false,
            resolution: WindowResolution::new(100, 100),
            ..Default::default()
        };
        let mut world = World::new();
        let entity = world
            .spawn((
                window.clone(),
                WindowImeState::default(),
                WindowImeClient::default(),
            ))
            .id();
        let mut ui = Ui::default();
        let (mut doc, _) = focusable_panel_doc(true);
        doc.dispatch(InputEvent::ImePreedit {
            text: "ni".into(),
            selection_utf16: Some(Utf16Range::new(0, 2)),
        });
        let layout_revision = doc.settled_layout_revision();
        let id = ui.mount_overlay(doc);
        let mut overlay = FretOverlay::new(&ui, OverlayKind::Screen);

        // First presentation while unfocused must leave ime_client and observation.ime cleared.
        let packet1 = make_packet(&window, 1);
        let stamp1 = packet1.presentation_stamp();
        overlay.pending.insert(
            (window.id, stamp1),
            vec![RecordedSurface {
                binding_generation: 0,
                layout_revision,
                id,
                target: RenderTarget::Window(window.id),
                stamp: stamp1,
                work: Default::default(),
                world: None,
                world_input_revision: 0,
            }],
        );
        overlay.on_presented(&mut world, &packet1).unwrap();
        {
            let surfaces = ui.surfaces.borrow();
            let obs = surfaces[&id].document.inner.observation.ime;
            assert!(surfaces[&id].ime_client.is_none());
            assert!(!obs.client_current && !obs.composing && !obs.enabled);
        }

        // Focus window, present -> IME enabled; then unfocus and present again -> cleared.
        window.focused = true;
        world.get_mut::<Window>(entity).unwrap().focused = true;
        let packet2 = make_packet(&window, 2);
        let stamp2 = packet2.presentation_stamp();
        overlay.pending.insert(
            (window.id, stamp2),
            vec![RecordedSurface {
                binding_generation: 0,
                layout_revision,
                id,
                target: RenderTarget::Window(window.id),
                stamp: stamp2,
                work: Default::default(),
                world: None,
                world_input_revision: 0,
            }],
        );
        overlay.on_presented(&mut world, &packet2).unwrap();
        assert!(
            ui.surfaces.borrow()[&id]
                .document
                .inner
                .observation
                .ime
                .client_current
        );

        window.focused = false;
        world.get_mut::<Window>(entity).unwrap().focused = false;
        let packet3 = make_packet(&window, 3);
        let stamp3 = packet3.presentation_stamp();
        overlay.pending.insert(
            (window.id, stamp3),
            vec![RecordedSurface {
                binding_generation: 0,
                layout_revision,
                id,
                target: RenderTarget::Window(window.id),
                stamp: stamp3,
                work: Default::default(),
                world: None,
                world_input_revision: 0,
            }],
        );
        overlay.on_presented(&mut world, &packet3).unwrap();
        {
            let surfaces = ui.surfaces.borrow();
            let obs = surfaces[&id].document.inner.observation.ime;
            assert!(surfaces[&id].ime_client.is_none());
            assert!(!obs.client_current && !obs.composing && !obs.enabled);
        }
        assert_eq!(
            *world.get::<WindowImeState>(entity).unwrap(),
            WindowImeState::default()
        );
        assert_eq!(
            *world.get::<WindowImeClient>(entity).unwrap(),
            WindowImeClient::default()
        );
    }
}

#[test]
fn causality_publish_refreshes_consecutive_invalid_geometry_screen_presentations() {
    use crate::{UiCausalState, UiPlugin};
    use nara_app::App;
    use nara_input::InputPlugin;

    let mut app = App::new();
    app.add_plugins((nara_asset::AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let window = Window {
        focused: true,
        resolution: WindowResolution::new(100, 100),
        ..Default::default()
    };
    app.world_mut().unwrap().spawn(window.clone());

    let (mut doc, _) = focusable_panel_doc(false);
    let stale_layout = doc.settled_layout_revision();
    doc.prepare(ViewportMetrics::new([220., 120.]), 1., 0.)
        .unwrap();
    assert_ne!(doc.settled_layout_revision(), stale_layout);
    let id = app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .mount_overlay(doc);

    let mut overlay = FretOverlay::new(app.world().non_send::<Ui>(), OverlayKind::Screen);
    let mut views = ExtractedViews::default();
    views.push(view(Mat4::IDENTITY));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();

    for frame_index in [4_u64, 5_u64] {
        let packet = build_render_frame_packet_for_source(
            source,
            frame_index,
            Some(window.id),
            [&window],
            &views,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let stamp = packet.presentation_stamp();
        overlay.pending.insert(
            (window.id, stamp),
            vec![RecordedSurface {
                binding_generation: 0,
                layout_revision: stale_layout,
                id,
                target: RenderTarget::Window(window.id),
                stamp,
                work: Default::default(),
                world: None,
                world_input_revision: 0,
            }],
        );
        overlay
            .on_presented(app.world_mut().unwrap(), &packet)
            .unwrap();
        app.update_with_delta(std::time::Duration::ZERO).unwrap();

        let snap = app.world().resource::<UiCausalState>().snapshot();
        assert!(app.world().non_send::<Ui>().presentation(id).is_none());
        assert!(!snap.presentation.geometry_valid);
        assert_eq!(snap.presentation.layout_revision, stale_layout);
        assert_eq!(snap.presentation.frame_index, frame_index);
        assert_eq!(snap.presentation.presentation_sequence, frame_index);
    }
}
