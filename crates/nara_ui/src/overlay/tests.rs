use nara_core::{Color, Vec2};
use nara_ecs::Entity;
use nara_render_core::{
    Extent2d, ExtractedViews, ViewLoadOp, ViewMapping3d,
    frame::build_render_frame_packet_for_source,
};
use nara_window::{CursorIcon, WindowResolution};

use super::*;
use crate::UiDocument;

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
    UiDocument::new(
        crate::parse_blueprint("template Panel { button width=100 height=100; }").unwrap(),
        "Panel",
    )
    .unwrap()
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn screen_overlay_submits_and_reuses_glyph_and_instance_data() {
    use nara_render_core::gpu::{
        GpuContext, GpuDeviceRequirements, RenderInput, RenderTargetView, Renderer,
    };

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
    let window = Window {
        resolution: WindowResolution::new(160, 80),
        ..Default::default()
    };
    let extent = Extent2d::new(160, 80).unwrap();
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
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let color_view = color.create_view(&Default::default());
    let mut ui = Ui::default();
    let panel = ui.mount(
        UiDocument::new(
            crate::parse_blueprint(
                r##"template Hud { text value="Fret" color="#ffffff" width=96 height=32; }"##,
            )
            .unwrap(),
            "Hud",
        )
        .unwrap(),
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let mut renderer = Renderer::new(gpu.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let world = World::new();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        viewport: ViewportRect::from_extent(extent).unwrap(),
        ..view(Mat4::IDENTITY)
    });

    for index in 1..=3 {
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
        let work = ui.work(panel).unwrap();
        assert!(work.draw_calls > 0 && work.glyphs > 0);
        if index == 1 {
            assert!(work.instance_upload_bytes > 0 && work.atlas_upload_bytes > 0);
        } else {
            assert_eq!(
                (work.instance_upload_bytes, work.atlas_upload_bytes),
                (0, 0)
            );
            assert_eq!((work.new_buffers, work.new_textures), (0, 0));
        }
    }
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
    for window in windows {
        let mut surfaces = ui.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&id).unwrap();
        surface.world_presented.insert(
            window,
            WorldUiPresentation {
                frame_index: 1,
                layout_revision: surface.document.prepared_revision(),
                mode,
                views: vec![RenderViewId::try_acquire().unwrap()],
            },
        );
    }
    let mut overlay = FretOverlay::new(&ui, OverlayKind::World);
    overlay.on_surface_invalidated(&mut world, windows[0]);
    assert_eq!(ui.document(id).unwrap().tree().focused(), Some(node));
    overlay.on_surface_invalidated(&mut world, windows[1]);
    assert_eq!(ui.document(id).unwrap().tree().focused(), None);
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
    let mut passes = nara_render_core::gpu::RenderPassRegistry::default();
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
    let presented = UiPresentation {
        window: window.id,
        frame_index: 1,
        work: UiFrameWork::default(),
    };
    let mut world_overlay = FretOverlay::new(&ui, OverlayKind::World);
    for (id, mode, view) in [
        (tested_id, tested, depth_view.id),
        (always_id, always, overlay_view.id),
    ] {
        world_overlay.recorded.push(RecordedSurface {
            id,
            presented,
            world: Some((view, mode, ui.document(id).unwrap().prepared_revision())),
        });
    }
    passes
        .register_overlay(
            crate::SCREEN_UI_PASS,
            FretOverlay::new(&ui, OverlayKind::Screen),
        )
        .unwrap();
    passes
        .register_view_overlay(
            nara_render_core::ViewDimension::ThreeD,
            crate::WORLD_UI_PASS,
            world_overlay,
        )
        .unwrap();
    passes.on_presented(&mut world, &frame(1)).unwrap();
    assert_eq!(world.get::<WindowCursorHint>(entity), Some(&hint));
    let panels = world.resource::<PresentedDepthPanels>();
    assert!(panels.contains(window.id, 1, depth_view.id));
    assert!(!panels.contains(window.id, 1, overlay_view.id));

    let other = WindowId::new(2);
    PresentedDepthPanels::publish(&mut world, other, 9, [depth_view.id]);
    passes.on_surface_invalidated(&mut world, window.id);
    assert_eq!(
        world.get::<WindowCursorHint>(entity),
        Some(&WindowCursorHint::Inherit)
    );
    let panels = world.resource::<PresentedDepthPanels>();
    assert!(!panels.contains(window.id, 1, depth_view.id));
    assert!(panels.contains(other, 9, depth_view.id));

    world.entity_mut(entity).insert(hint);
    PresentedDepthPanels::publish(&mut world, window.id, 1, [depth_view.id]);
    passes.on_presented(&mut world, &frame(2)).unwrap();
    assert_eq!(
        world.get::<WindowCursorHint>(entity),
        Some(&WindowCursorHint::Inherit)
    );
    assert!(
        !world
            .resource::<PresentedDepthPanels>()
            .contains(window.id, 1, depth_view.id)
    );
}
