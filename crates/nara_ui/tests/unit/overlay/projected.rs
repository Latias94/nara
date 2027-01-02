use super::*;
use crate::{FloatingText, ProjectedWorldHud, UiPlugin, WorldBar, WorldLabel};
use nara_app::App;
use nara_asset::AssetPlugin;
use nara_input::InputPlugin;
use nara_render_core::gpu::{RenderInput, RenderTargetView, Renderer};
use nara_scene::spatial::{SpatialPlugin, Transform};

const HUD: &str = r#"@fret(1)
export struct Item {
    id: String
    kind: String
    x: Number
    y: Number
    text: String
    color: Color
    font_size: Number
    width: Number
    height: Number
    value: Number
    background: Color
}
extern readonly items: List<Item>
export component Hud() {
    for item in items key item.id {
        if (item.kind == "bar") {
            row(inset_start: (item.x - item.width * 0.5) * 1px,
                inset_top: (item.y - item.height * 0.5) * 1px,
                w: item.width * 1px, h: item.height * 1px, bg: item.background) {
                frame(w: item.width * item.value * 1px, h: item.height * 1px, bg: item.color)
            }
        } else {
            text(item.text, color: item.color, font_size: item.font_size * 1px,
                 inset_start: (item.x - 48) * 1px, inset_top: (item.y - 12) * 1px,
                 w: 96px, h: 24px, text_align: .center)
        }
    }
}"#;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn projected_rows_share_one_fret_surface() {
    let extent = Extent2d::new(320, 160).unwrap();
    let window = Window {
        resolution: WindowResolution::new(320, 160),
        ..Default::default()
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, SpatialPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let projection = nara_core::camera::rh::proj::directx::perspective_infinite_reverse(
        std::f32::consts::FRAC_PI_2,
        2.0,
        0.1,
    );
    let camera = ExtractedView {
        viewport: ViewportRect::from_extent(extent).unwrap(),
        load: ViewLoadOp::Clear(Color::srgb(0.06, 0.11, 0.17)),
        ..view(projection)
    };
    let mut views = ExtractedViews::default();
    views.push(camera);
    world.insert_resource(views.clone());
    for (x, name, value) in [(-1.0, "Scout", 0.75), (1.0, "Sentinel", 0.25)] {
        world.spawn((
            Transform::from_xyz(x, 0.0, -1.0),
            WorldLabel::new(name),
            WorldBar {
                value,
                offset: Vec3::NEG_Y * 0.25,
                ..WorldBar::health()
            },
            FloatingText {
                color: Color::YELLOW,
                elapsed_secs: 0.4,
                ..FloatingText::new("+5")
            },
        ));
    }
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    let hud = world.resource::<ProjectedWorldHud>();
    assert_eq!(hud.items().len(), 6);
    let mut document = UiDocument::from_fretb(&crate::compile_fretb(HUD).unwrap(), "Hud").unwrap();
    let items = document.data_mut().path("items");
    assert!(
        document
            .data_mut()
            .set(items, hud.overlay_rows(camera.id, 1.0))
    );
    let mut ui = Ui::default();
    let id = ui.mount_overlay(document);
    let gpu = ui_gpu();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let color = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("Projected HUD"),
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
    let mut renderer = Renderer::new(gpu.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 1..=2 {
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
        renderer
            .render_to_view(
                world,
                &RenderInput::capture(world, packet),
                RenderTargetView {
                    view: &color.create_view(&Default::default()),
                    format,
                    extent,
                },
            )
            .unwrap();
        let work = ui.work(id).unwrap();
        assert!(work.glyphs > 0);
        if index == 2 {
            assert_eq!(work.new_textures, 0);
        }
    }
    let pixels = readback(&gpu, &color, extent);
    if let Some(path) = std::env::var_os("NARA_HUD_CAPTURE_PNG") {
        nara_render_host::write_rgba8_png(path, extent.width, extent.height, &pixels).unwrap();
    }
    let green = |x: usize| pixels[(100 * 320 + x) * 4 + 1];
    assert!(green(80) > 180 && green(210) > 180 && green(240) < 80);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_world_hud_draws_both_views_on_an_image_without_manual_binding() {
    let extent = Extent2d::new(480, 160).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, SpatialPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let projection = nara_core::camera::rh::proj::directx::perspective_infinite_reverse(
        std::f32::consts::FRAC_PI_2,
        1.5,
        0.1,
    );
    let mut views = ExtractedViews::default();
    for x in [0, 240] {
        views.push(ExtractedView {
            camera_entity: world.spawn_empty().id(),
            viewport: ViewportRect::new(x, 0, 240, 160).unwrap(),
            target: RenderTarget::Image(image),
            order: x as i32,
            load: ViewLoadOp::ClearViewport(Color::srgb(0.1, 0.17, 0.24)),
            ..view(projection)
        });
    }
    world.insert_resource(views.clone());
    world.spawn((
        Transform::from_xyz(0.0, 0.0, -1.0),
        WorldLabel::new("Sentinel"),
        WorldBar {
            value: 0.5,
            offset: Vec3::NEG_Y * 0.3,
            ..WorldBar::health()
        },
        FloatingText {
            color: Color::YELLOW,
            font_size: 22.0,
            elapsed_secs: 0.45,
            fade_out: false,
            ..FloatingText::new("+15")
        },
    ));
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    let ui = world.non_send::<Ui>();
    let [id] = ui.surface_ids()[..] else {
        panic!("expected one stock HUD")
    };
    assert_eq!(ui.surface_mode(id), Some(UiSurfaceMode::Offscreen(image)));
    let gpu = ui_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        None,
        [],
        &views,
        Some(RenderImagePacket::new(image, extent).unwrap()),
        None,
    )
    .unwrap()
    .unwrap();
    let (output, _) = renderer
        .render_to_image(world, &RenderInput::capture(world, packet))
        .unwrap();
    let pixels = readback(&gpu, output.native_texture().unwrap(), extent);
    if let Some(path) = std::env::var_os("NARA_STOCK_HUD_CAPTURE_PNG") {
        nara_render_host::write_rgba8_png(path, extent.width, extent.height, &pixels).unwrap();
    }
    let pixel = |x: usize, y: usize| &pixels[(480 * y + x) * 4..][..3];
    for x in [120, 360] {
        assert!(pixel(x - 18, 104)[1] > 180 && pixel(x + 18, 104)[1] < 80);
        assert!(
            (x - 32..x + 32).any(|col| pixel(col, 80)[2] > 160),
            "missing label"
        );
        assert!(
            (x - 22..x + 22).any(|col| pixel(col, 44)[0] > 180),
            "missing floating text"
        );
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stock_world_hud_window_capture_preserves_physical_bar_at_double_dpi() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, SpatialPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let extent = Extent2d::new(320, 160).unwrap();
    let mut resolution = WindowResolution::new(extent.width, extent.height);
    resolution.scale_factor = 2.0;
    let window = world
        .spawn(Window {
            resolution,
            ..Default::default()
        })
        .id();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        viewport: ViewportRect::from_extent(extent).unwrap(),
        load: ViewLoadOp::Clear(Color::srgb(0.1, 0.17, 0.24)),
        ..view(
            nara_core::camera::rh::proj::directx::perspective_infinite_reverse(
                std::f32::consts::FRAC_PI_2,
                2.0,
                0.1,
            ),
        )
    });
    world.insert_resource(views.clone());
    world.spawn((
        Transform::from_xyz(0.5, 0.0, -1.0),
        WorldLabel::new("Sentinel"),
        WorldBar {
            value: 0.5,
            offset: Vec3::NEG_Y * 0.3,
            ..WorldBar::health()
        },
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let [id] = app.world().non_send::<Ui>().surface_ids()[..] else {
        panic!("expected stock HUD")
    };
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .document_mut(id)
        .unwrap()
        .set_language_profile(crate::UiLanguageProfile::new("ar"))
        .unwrap();
    let world = app.world();
    let ui = world.non_send::<Ui>();
    let window = world.get::<Window>(window).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let packet = build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Some(window.id),
        [window],
        &views,
        None,
        None,
    )
    .unwrap()
    .unwrap()
    .with_image_target(image)
    .unwrap();
    let gpu = ui_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    renderer.passes_mut().prepare(world, &packet);
    let (output, _) = renderer
        .render_to_image(world, &RenderInput::capture(world, packet))
        .unwrap();
    let pixels = readback(&gpu, output.native_texture().unwrap(), extent);
    if let Some(path) = std::env::var_os("NARA_CAPTURE_HUD_PNG") {
        nara_render_host::write_rgba8_png(path, extent.width, extent.height, &pixels).unwrap();
    }
    let green = |x: usize| pixels[(104 * 320 + x) * 4 + 1];
    assert!(green(162) < 80 && green(166) > 180 && green(198) > 180 && green(202) < 80);
    assert_eq!(ui.document(id).unwrap().scale_factor(), 2.0);
    assert!(ui.presentation(id).is_none());
    renderer.check_errors().unwrap();
}
