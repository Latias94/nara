use super::*;
use crate::{FloatingText, ProjectedWorldHud, UiPlugin, WorldBar, WorldLabel};
use nara_app::App;
use nara_asset::AssetPlugin;
use nara_input::InputPlugin;
use nara_render_core::gpu::{RenderInput, RenderTargetView, Renderer};
use nara_scene::spatial::{Spatial3dPlugin, Transform3d};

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
    app.add_plugins((AssetPlugin, InputPlugin, Spatial3dPlugin, UiPlugin))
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
            Transform3d::from_xyz(x, 0.0, -1.0),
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
