#![cfg(all(
    feature = "wgpu",
    feature = "ui-inspect",
    feature = "fret-source",
    any(unix, windows)
))]

use std::{path::PathBuf, time::Duration};

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_dev_protocol::ui_inspect::UiInspectReport;
use nara_input::InputPlugin;
use nara_render_core::RenderPlugin;

use nara_ui::{
    Ui, UiDocument, UiId, UiPlugin, dispatch_synthetic_click, inspect_surface, parse_blueprint,
    ui_hit_test,
};
use nara_window::{Window, WindowPlugin, WindowResolution};

const HUD: &str = r#"@fret(1)
action launch() = "flight.launch"

skin Eyebrow {
    font_size: 13px
    font_weight: 600
    color: #71e2c5
}

export component Hud() {
    col(w: 640px, h: 360px, pad: 40px, bg: #081324) {
        col(w: 560px, h: 280px, pad: 28px, gap: 12px, bg: #13273e, radius: 18px, border_color: #31516a, border_width: 1px) {
            row(gap: 10px, h: 22px) {
                frame(w: 5px, h: 16px, bg: #71e2c5, radius: 2px)
                text("ORBITAL RELAY    /    07", skin: Eyebrow)
            }
            text("Meridian Station", font_size: 34px, font_weight: 700, color: #f1f6ff, h: 48px)
            row(h: 24px) {
                text("Uplink strength", w: 448px, color: #adc4dc, font_size: 16px)
                text("82%", color: #71e2c5, font_size: 16px)
            }
            row(w: 500px, h: 8px, bg: #2e4862, radius: 4px) {
                frame(w: 410px, h: 8px, bg: #71e2c5, radius: 4px)
            }
            frame(h: 8px)
            row(gap: 24px, h: 48px) {
                button(key: "launch", label: "Launch probe", w: 176px, h: 48px, bg: #71e2c5, radius: 9px) {
                    on click => emit launch()
                    text("Launch probe", anchor: .center, font_size: 17px, font_weight: 600, color: #092a32, hit: .none)
                }
                col(pad: 12px) {
                    text("Flight systems ready", font_size: 16px, color: #adc4dc)
                }
            }
        }
    }
}"#;

// nara_ui enables only the host PNG codec. GPU jobs that enable the host
// runner can also build this test with cargo rustc --features
// nara_render_host/offscreen --test ui_inspect_gpu -- --cfg nara_ui_host_runner.
#[allow(
    unexpected_cfgs,
    reason = "the host runner is a test-only rustc opt-in"
)]
mod backend {
    use super::*;
    use nara_render_core::gpu::GpuContext;

    #[cfg(nara_ui_host_runner)]
    pub fn render(
        app: App,
        gpu: GpuContext,
        _window: Window,
        inspect: impl FnOnce(&mut Ui) -> UiInspectReport,
    ) -> (Vec<u8>, UiInspectReport) {
        use nara_render_host::OffscreenRunner;
        let mut runner = OffscreenRunner::new_window(gpu, app, Default::default()).unwrap();
        let frame = runner.step(Duration::from_millis(16)).unwrap();
        let pixels = runner.readback_primary(&frame).unwrap();
        let result = runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| inspect(&mut world.non_send_mut::<Ui>()))
            })
            .unwrap();
        assert!(result.post_operation_fault.is_none());
        runner.finish().unwrap();
        (pixels, result.output)
    }

    #[cfg(not(nara_ui_host_runner))]
    pub fn render(
        mut app: App,
        gpu: GpuContext,
        window: Window,
        inspect: impl FnOnce(&mut Ui) -> UiInspectReport,
    ) -> (Vec<u8>, UiInspectReport) {
        use nara_render_core::{
            Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
            RenderImage2d, RenderImagePacket,
            gpu::{FrameReadback, Renderer},
        };

        let extent = Extent2d::new(
            window.resolution.physical_width,
            window.resolution.physical_height,
        )
        .unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let mut renderer = Renderer::new(gpu);
        renderer.adopt_passes(app.world_mut().unwrap()).unwrap();
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut builder =
            RenderFrameBuilder::new(generation, 1, app.world().resource::<ExtractedViews>());
        builder.primary_window(Some(window.id));
        builder.add_window(&window, true);
        let frame = builder
            .build()
            .unwrap()
            .with_window_backing(window.id, image)
            .unwrap();
        let output = renderer.render_frame(app.world(), &frame, &[]).unwrap();
        let pixels = FrameReadback::default()
            .read_image_rgba8(
                renderer.context(),
                &output.images[0].1,
                Duration::from_secs(10),
            )
            .unwrap();
        renderer.poll_gpu().unwrap();
        let packet = output
            .report
            .presented_packet(frame.packets()[0].target())
            .unwrap();
        let world = app.world_mut().unwrap();
        renderer.passes_mut().on_presented(world, packet).unwrap();
        (pixels, inspect(&mut world.non_send_mut::<Ui>()))
    }
}

// A RenderImage2d backs the logical window so DPI uses the ordinary HUD projection.
fn preview(
    document: UiDocument,
    width: u32,
    height: u32,
    scale: f32,
    on_ready: impl FnOnce(&mut Ui, UiId, &UiInspectReport),
) -> (Vec<u8>, UiInspectReport) {
    use nara_render_core::gpu::{GpuContext, GpuDeviceRequirements};
    let physical = |v: u32| (v as f32 * scale).round() as u32;
    let resolution = WindowResolution::new(physical(width), physical(height))
        .with_scale_factor(f64::from(scale));
    let window = Window::new("HUD preview", resolution);
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        RenderPlugin::default(),
        WindowPlugin {
            primary_window: Some(window.clone()),
        },
        UiPlugin,
    ))
    .unwrap();
    let id = app
        .world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .mount_overlay(document);
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    };
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(descriptor),
        None,
        app.world().resource::<GpuDeviceRequirements>().clone(),
    )
    .unwrap();
    let (pixels, report) = backend::render(app, gpu, window, |ui| {
        let report = inspect_surface(ui, id, 256).unwrap();
        on_ready(ui, id, &report);
        report
    });
    if let Some(directory) = std::env::var_os("NARA_UI_INSPECT_VISUAL_DIR") {
        let directory = PathBuf::from(directory);
        std::fs::create_dir_all(&directory).unwrap();
        nara_render_host::png::write_rgba8_png(
            directory.join(format!("ui_preview_dpi{scale}.png")),
            physical(width),
            physical(height),
            &pixels,
        )
        .unwrap();
    }
    (pixels, report)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn offscreen_hud_preview_and_input_at_two_scales() {
    for scale in [1., 2.] {
        let document = UiDocument::new(parse_blueprint(HUD).unwrap(), "Hud").unwrap();
        let (pixels, report) = preview(document, 640, 360, scale, |ui, id, report| {
            let surface = &report.surfaces[0];
            assert_eq!(
                [
                    surface.logical_width,
                    surface.logical_height,
                    surface.scale_factor
                ],
                [640., 360., scale]
            );
            assert!(
                surface.presented_frame.is_some() && !surface.stale_geometry,
                "{surface:?}"
            );
            let button = report
                .nodes
                .iter()
                .find(|n| n.key.as_deref() == Some("launch"))
                .unwrap();
            assert!(button.visible && button.interactive);
            let [x, y, w, h] = button.rect;
            let point = [x + w / 2., y + h / 2.];
            let revision = Some(surface.layout_revision);
            let hit = ui_hit_test(ui, id, point, scale, revision).unwrap();
            assert_eq!(hit.top_interactive, Some(button.node_id));
            let receipt = dispatch_synthetic_click(ui, id, point, scale, revision).unwrap();
            assert!(receipt.consumed && !receipt.stale_rejected);
            assert_eq!(receipt.target_node, Some(button.node_id));
            assert_eq!(receipt.physical_point, Some(point.map(|v| v * scale)));
            assert_eq!(receipt.emitted_actions, ["flight.launch"]);
            ui.document_mut(id)
                .unwrap()
                .prepare_for_inspection(600., 320., scale)
                .unwrap();
            assert!(inspect_surface(ui, id, 0).unwrap().surfaces[0].stale_geometry);
            let current = Some(ui.document(id).unwrap().layout_revision());
            assert!(
                ui_hit_test(ui, id, point, scale, current)
                    .unwrap()
                    .stale_frame
            );
            let stroke = nara_ui::core::KeyStroke::logical(
                nara_ui::core::KeyCode::Enter,
                Default::default(),
            );
            for r in [
                dispatch_synthetic_click(ui, id, point, scale, current).unwrap(),
                nara_ui::dispatch_synthetic_key(ui, id, stroke, scale, current).unwrap(),
            ] {
                assert!(r.stale_rejected && !r.consumed && r.emitted_actions.is_empty());
            }
        });
        assert_eq!(pixels.len(), 640 * 360 * 4 * (scale * scale) as usize);
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[1] > 180 && p[0] < 150 && p[3] == 255)
                .count()
                > 1000
        );
        assert!(!report.truncated && report.total_nodes == report.nodes.len());
        // Look inside the glyph box so neither the panel nor rounded corners
        // can stand in for a missing dark caption on the mint button.
        let caption = report
            .nodes
            .iter()
            .find(|n| n.text.as_deref() == Some("Launch probe"))
            .unwrap();
        assert!(caption.visible && !caption.clipped_text);
        let [x, y, w, h] = caption.rect.map(|v| (v * scale).round() as usize);
        let ink = pixels
            .chunks_exact(640 * scale as usize * 4)
            .skip(y)
            .take(h)
            .flat_map(|row| row.as_chunks::<4>().0.iter().skip(x).take(w))
            .filter(|p| p[0] < 60 && p[1] < 110 && p[3] == 255)
            .count();
        assert!(ink > 100, "missing button caption at {scale}x");
    }
}
