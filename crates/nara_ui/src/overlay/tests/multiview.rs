use std::{path::PathBuf, time::Duration};

use fret_core::{PointerButton, UiValue, layout::Length};
use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{
    Quat,
    camera::rh::{proj::directx, view::look_at_mat4},
};
use nara_ecs::bevy_ecs::message::Messages;
use nara_input::{
    ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPlugin, InputPointerId, InputSeatId,
    InputWindowId, MouseButton,
};
use nara_render_core::{
    RenderFrameBuilder, RenderImageTargets, WorldInputMapping2d,
    gpu::{PooledTextureDescriptor, RenderTargetView, RenderViewPass, Renderer, ViewGraph},
    graph::PassId,
    runtime_integration::publish_presented_world_frame,
};
use nara_scene::spatial::{Spatial3dPlugin, Transform3d};

use super::*;
use crate::{UiActionEvent, UiPlugin, WorldUiBillboard, WorldUiMount};

const PANEL_SIZE: Vec2 = Vec2::splat(2.0);
const PANEL_PIXELS: f32 = 128.0;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn split_screen_and_rtt_present_each_world_ui_billboard_and_reuse_gpu_resources() {
    let gpu = ui_gpu();
    let adapter = gpu.adapter().get_info();
    if std::env::var("NARA_REQUIRE_HARDWARE_GPU").as_deref() == Ok("1") {
        assert_ne!(adapter.device_type, wgpu::DeviceType::Cpu);
    }
    eprintln!(
        "World UI test on {} ({:?}, {:?})",
        adapter.name, adapter.backend, adapter.device_type
    );

    let extent = Extent2d::new(256, 128).unwrap();
    let image_extent = Extent2d::new(128, 128).unwrap();
    let image =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), image_extent).unwrap();
    let window = Window {
        id: WindowId::new(19),
        resolution: WindowResolution::new(extent.width, extent.height),
        focused: true,
        ..Default::default()
    };
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let color = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("World UI split screen"),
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
    let color_view = color.create_view(&Default::default());
    let window_target = RenderTargetView {
        view: &color_view,
        format,
        extent,
    };

    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, Spatial3dPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    let mut image_targets = RenderImageTargets::default();
    image_targets.insert(image);
    world.insert_resource(image_targets);
    let mut document = UiDocument::new(
        crate::parse_blueprint(
            r#"@fret(1)
            extern readonly warm: Bool = "warm"
            extern readonly button_width: Length = "button_width"
            action orange() = "orange"
            action blue() = "blue"
            template Panel {
                row {
                    width: 128px; height: 128px
                    box {
                        bg: warm ? #ec6f31 : #34d05a
                        width: 64px; height: 128px
                        backdrop-blur: 6px
                        button { width: button_width; height: 40px; on click => emit orange() }
                    }
                    box {
                        bg: #249fd0; width: 64px; height: 128px
                        button { width: 64px; height: 40px; on click => emit blue() }
                    }
                }
            }
        "#,
        )
        .unwrap(),
        "Panel",
    )
    .unwrap();
    let warm = document.data_mut().path("warm");
    let button_width = document.data_mut().path("button_width");
    assert!(document.data_mut().set(warm, UiValue::Bool(true)));
    assert!(
        document
            .data_mut()
            .set(button_width, UiValue::Length(Length::Px(64.0)))
    );
    let id = world.non_send_mut::<Ui>().mount(
        document,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    let (mut panel, mount) = WorldUiMount::from_ui_id(id, PANEL_SIZE, image_extent);
    panel.billboard = WorldUiBillboard::Spherical;
    panel.render_layers = RenderLayers::layer(3);
    let authored = Transform3d {
        rotation: Quat::from_rotation_y(0.15),
        ..Transform3d::IDENTITY
    };
    let entity = world.spawn((authored, panel, mount)).id();
    let eyes = [Vec3::Z * 4.0, Vec3::X * 4.0, Vec3::new(0.0, 2.4, 3.2)];
    let projection = directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
    let views = eyes.map(|eye| look_at_mat4(eye, Vec3::ZERO, Vec3::Y));
    let mut extracted = ExtractedViews::default();
    for (index, world_to_camera) in views.into_iter().enumerate() {
        let side = index == 1;
        // Deliberately supply a conflicting ECS camera pose to exercise the captured mapping.
        let camera = world
            .spawn((
                Transform3d::from_translation(Vec3::NEG_Z),
                RenderLayers::layer(3),
            ))
            .id();
        let mapping = if side {
            ViewMapping3d::new(projection * world_to_camera)
        } else {
            ViewMapping3d::from_camera(world_to_camera.inverse(), projection)
        }
        .unwrap();
        let target = if index == 2 {
            RenderTarget::Image(image.image())
        } else {
            RenderTarget::PrimaryWindow
        };
        extracted.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            target,
            ViewportRect::new(if side { 128 } else { 0 }, 0, 128, 128).unwrap(),
            mapping,
            i32::from(side),
            (!side).then_some(Color::BLACK),
        ));
    }
    app.update_with_delta(Duration::ZERO).unwrap();

    let mut renderer = Renderer::new(gpu.clone());
    renderer.adopt_passes(app.world_mut().unwrap()).unwrap();
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, DepthClear)
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut rendered_frames = 0;
    let mut last_stamp = None;
    for index in 1..=6 {
        let mut batch = RenderFrameBuilder::new(generation, index, &extracted);
        batch.primary_window(Some(window.id));
        batch.add_window(&window, true);
        batch.add_image(image);
        let batch = batch.build().unwrap();
        let window_packet = batch
            .packets()
            .iter()
            .find(|packet| matches!(packet.target(), RenderFrameTarget::Window(_)))
            .unwrap();
        let image_packet = batch
            .packets()
            .iter()
            .find(|packet| matches!(packet.target(), RenderFrameTarget::Image(_)))
            .unwrap();
        let output = renderer
            .render_frame(app.world(), &batch, &[(window.id, window_target)])
            .unwrap();
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(output.report.submission.clone()),
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
        renderer.check_errors().unwrap();

        assert!(output.report.includes_target(window_packet.target()));
        assert!(output.report.includes_target(image_packet.target()));
        assert_eq!(output.report.view_count(window_packet.target()), 2);
        assert_eq!(output.report.view_count(image_packet.target()), 1);
        assert!(output.report.pass_count(window_packet.target()) >= 2);
        assert!(output.report.pass_count(image_packet.target()) > 0);
        assert!(output.report.draw_calls(window_packet.target()) >= 2);
        assert!(output.report.draw_calls(image_packet.target()) > 0);
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].0, image);
        assert_eq!(
            output.images[0].1.producer().unwrap().ticket(),
            output.report.ticket.ticket()
        );
        rendered_frames += 1;

        let window_packet = output
            .report
            .presented_packet(window_packet.target())
            .unwrap();
        let world = app.world_mut().unwrap();
        renderer
            .passes_mut()
            .on_presented(world, window_packet)
            .unwrap();
        publish_presented_world_frame(world, window_packet, Some(WorldInputMapping2d::identity()));
        let stamp = window_packet.presentation_stamp();
        assert_eq!(Some(stamp), output.images[0].1.presentation_stamp());
        let ui = world.non_send::<Ui>();
        assert_eq!(world.get::<Transform3d>(entity), Some(&authored));
        assert_eq!(
            world.get::<GlobalTransform3d>(entity).unwrap().matrix(),
            authored.matrix()
        );
        let presentations: Vec<_> = extracted
            .as_slice()
            .iter()
            .zip(eyes)
            .map(|(view, eye)| {
                let target = view
                    .target
                    .window_id(Some(window.id))
                    .map_or(view.target, RenderTarget::Window);
                let presented = ui.world_presentation(id, target, view.id, stamp).unwrap();
                assert_eq!(&presented.view, view);
                assert!(presented.work.draw_calls > 0);
                let UiSurfaceMode::WorldSpace3d { transform, .. } = presented.mode else {
                    panic!("expected world UI geometry");
                };
                assert!(
                    transform
                        .z_axis
                        .truncate()
                        .abs_diff_eq(eye.normalize(), 1e-5)
                );
                let local = Vec2::new(91.0, 36.0);
                let pixel = panel_pixel(*view, eye, local);
                let ray = view.viewport_to_ray(pixel).unwrap();
                let hit = presented.mode.intersect_world_ray(ray).unwrap();
                assert!(Vec2::new(hit.x, hit.y).abs_diff_eq(local, 1e-3));
                if let Some(last) = last_stamp {
                    assert!(ui.world_presentation(id, target, view.id, last).is_none());
                }
                presented
            })
            .collect();
        if index > 3 {
            assert!(rendered_frames > 0);
            assert_eq!(output.report.work.created_buffer_calls, 0);
            assert_eq!(output.report.work.created_texture_calls, 0);
            for present in &presentations {
                assert_eq!(
                    (present.work.new_buffers, present.work.new_textures),
                    (0, 0)
                );
            }
        }
        if index == 6 {
            let split = readback(&gpu, &color, extent);
            let rtt = readback(
                &gpu,
                output.images[0].1.native_texture().unwrap(),
                image_extent,
            );
            for (index, (present, eye)) in presentations.iter().zip(eyes).enumerate() {
                let (pixels, extent) = if index == 2 {
                    (&rtt, image_extent)
                } else {
                    (&split, extent)
                };
                assert_panel_colors(pixels, extent, present.view, eye);
            }
            dump_readback("world-ui-split", extent, &split);
            dump_readback("world-ui-rtt", image_extent, &rtt);
        }
        last_stamp = Some(stamp);
        drop(output);
        renderer.check_errors().unwrap();
    }
    assert_eq!(rendered_frames, 6);

    let views = extracted.as_slice();
    let clicks = [
        panel_pixel(views[0], eyes[0], Vec2::new(32.0, 20.0)),
        panel_pixel(views[1], eyes[1], Vec2::new(96.0, 20.0)),
    ];
    assert_window_clicks(&mut app, window.id, clicks);

    let mut window_views = ExtractedViews::default();
    for &view in &views[..2] {
        window_views.push(view);
    }
    let window_frame = |index, views: &ExtractedViews| {
        let mut batch = RenderFrameBuilder::new(generation, index, views);
        batch.primary_window(Some(window.id));
        batch.add_window(&window, true);
        batch.build().unwrap()
    };
    let first = window_frame(7, &window_views);
    let mut shifted_views = ExtractedViews::default();
    for (view, eye) in views[..2].iter().zip(eyes) {
        shifted_views.push(ExtractedView {
            mapping: ViewMapping3d::new(projection * look_at_mat4(-eye, Vec3::ZERO, Vec3::Y))
                .unwrap()
                .into(),
            ..*view
        });
    }
    let second = window_frame(8, &shifted_views);
    let submit = |renderer: &mut Renderer, world: &World, batch: &nara_render_core::RenderFrame| {
        renderer
            .render_frame(world, batch, &[(window.id, window_target)])
            .unwrap()
            .report
            .presented_packet(batch.packets()[0].target())
            .unwrap()
            .clone()
    };
    let first = submit(&mut renderer, app.world(), &first);
    let second = submit(&mut renderer, app.world(), &second);
    let world = app.world_mut().unwrap();
    renderer.passes_mut().on_presented(world, &first).unwrap();
    publish_presented_world_frame(world, &first, Some(WorldInputMapping2d::identity()));
    let stamp = first.presentation_stamp();
    let window_id = RenderTarget::Window(window.id);
    let rtt_id = RenderTarget::Image(image.image());
    for view in &views[..2] {
        let ui = world.non_send::<Ui>();
        assert_eq!(
            ui.world_presentation(id, window_id, view.id, stamp)
                .unwrap()
                .view,
            *view
        );
        assert!(
            ui.world_presentation(id, window_id, view.id, second.presentation_stamp())
                .is_none()
        );
    }
    renderer
        .passes_mut()
        .discard_window_submission(window.id, second.presentation_stamp());
    renderer.passes_mut().on_presented(world, &second).unwrap();
    assert!(
        world
            .non_send::<Ui>()
            .world_presentation(id, window_id, views[0].id, stamp)
            .is_some()
    );

    let before_reinsert = last_stamp.unwrap();
    assert!(
        world
            .non_send::<Ui>()
            .world_presentation(id, rtt_id, views[2].id, before_reinsert)
            .is_some()
    );
    let mut targets = world.resource_mut::<RenderImageTargets>();
    targets.remove(image.image());
    targets.insert(image);
    assert!(
        world
            .non_send::<Ui>()
            .world_presentation(id, rtt_id, views[2].id, before_reinsert)
            .is_none()
    );
    app.update_with_delta(Duration::ZERO).unwrap();

    let mut image_views = ExtractedViews::default();
    image_views.push(views[2]);
    let submit_image = |renderer: &mut Renderer, world: &World, index| {
        let mut batch = RenderFrameBuilder::new(generation, index, &image_views);
        batch.add_image_targets(world.resource::<RenderImageTargets>());
        renderer
            .render_frame(world, &batch.build().unwrap(), &[])
            .unwrap()
    };
    assert!(
        send_window_buttons(
            &mut app,
            window.id,
            [(clicks[0], ButtonTransitionPhase::Pressed)]
        )
        .is_empty()
    );
    let ui = app.world().non_send::<Ui>();
    let (layout, paint, focus) = {
        let document = ui.document(id).unwrap();
        assert_eq!(
            document.mouse_capture_button(),
            Some(PointerButton::Primary)
        );
        (
            document.layout_revision(),
            document.prepared_revision(),
            document.tree().focused().unwrap(),
        )
    };
    {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        assert!(
            ui.document_mut(id)
                .unwrap()
                .data_mut()
                .set(warm, UiValue::Bool(false))
        );
    }
    let repaint = submit_image(&mut renderer, app.world(), 9);
    let texture = repaint.images[0].1.native_texture().unwrap();
    let pixels = readback(&gpu, texture, image_extent);
    let pixel = panel_pixel(views[2], eyes[2], Vec2::new(32.0, 96.0));
    let index = (pixel.y as usize * image_extent.width as usize + pixel.x as usize) * 4;
    assert!(pixels[index + 1] > 150 && pixels[index] < 100);
    dump_readback("world-ui-rtt-repaint", image_extent, &pixels);
    let ui = app.world().non_send::<Ui>();
    {
        let document = ui.document(id).unwrap();
        assert!(document.prepared_revision() > paint);
        assert_eq!(document.layout_revision(), layout);
        assert_eq!(document.tree().focused(), Some(focus));
        assert_eq!(
            document.mouse_capture_button(),
            Some(PointerButton::Primary)
        );
    }
    assert!(
        ui.surfaces.borrow()[&id]
            .world_focus_presentation(window.id, stamp)
            .is_some()
    );
    assert_eq!(
        send_window_buttons(
            &mut app,
            window.id,
            [(clicks[0], ButtonTransitionPhase::Released)]
        ),
        ["orange"]
    );
    assert_window_clicks(&mut app, window.id, clicks);

    {
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        assert!(
            ui.document_mut(id)
                .unwrap()
                .data_mut()
                .set(button_width, UiValue::Length(Length::Px(32.0)))
        );
    }
    let resized = submit_image(&mut renderer, app.world(), 10);
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(id).unwrap().layout_revision() > layout);
    assert!(
        ui.world_presentation(id, window_id, views[0].id, stamp)
            .is_none()
    );
    assert!(
        ui.surfaces.borrow()[&id]
            .world_focus_presentation(window.id, stamp)
            .is_none()
    );
    let resized_stamp = resized.images[0].1.presentation_stamp().unwrap();
    assert!(
        ui.world_presentation(id, rtt_id, views[2].id, resized_stamp)
            .is_some()
    );
    renderer.check_errors().unwrap();
}

fn panel_pixel(view: ExtractedView, eye: Vec3, local: Vec2) -> Vec2 {
    let back = eye.normalize();
    let right = Vec3::Y.cross(back).normalize();
    let up = back.cross(right);
    let offset = (local / PANEL_PIXELS - Vec2::splat(0.5)) * PANEL_SIZE;
    view.world_to_viewport_3d(right * offset.x - up * offset.y)
        .unwrap()
        .truncate()
}

fn assert_panel_colors(pixels: &[u8], extent: Extent2d, view: ExtractedView, eye: Vec3) {
    let read = |local| {
        let point = panel_pixel(view, eye, local);
        let pos = (point.y as usize * extent.width as usize + point.x as usize) * 4;
        &pixels[pos..pos + 4]
    };
    let orange = read(Vec2::new(32.0, 96.0));
    let blue = read(Vec2::new(96.0, 96.0));
    assert!(
        orange[0] > 150 && orange[2] < 100,
        "orange pixel {orange:?} in {:?}",
        view.id
    );
    assert!(
        blue[2] > 150 && blue[0] < 100,
        "blue pixel {blue:?} in {:?}",
        view.id
    );
}

fn assert_window_clicks(app: &mut App, window: WindowId, positions: [Vec2; 2]) {
    let buttons = positions.into_iter().flat_map(|position| {
        [
            ButtonTransitionPhase::Pressed,
            ButtonTransitionPhase::Released,
        ]
        .map(|phase| (position, phase))
    });
    assert_eq!(
        send_window_buttons(app, window, buttons),
        ["orange", "blue"]
    );
}

fn send_window_buttons(
    app: &mut App,
    window: WindowId,
    buttons: impl IntoIterator<Item = (Vec2, ButtonTransitionPhase)>,
) -> Vec<String> {
    let edges = buttons.into_iter().map(|(position, phase)| {
        InputEdge::new(
            InputWindowId::new(window.get()),
            InputSeatId::PRIMARY,
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button: MouseButton::Left,
                phase,
                position: Some(position),
            },
        )
    });
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<InputEdge>>()
        .write_batch(edges);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<UiActionEvent>>()
        .drain()
        .filter_map(|event| event.name)
        .collect()
}

fn dump_readback(name: &str, extent: Extent2d, pixels: &[u8]) {
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let directory = PathBuf::from(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let file = format!("{name}.{}x{}.rgba", extent.width, extent.height);
        std::fs::write(directory.join(file), pixels).unwrap();
    }
}

struct DepthClear;

impl RenderViewPass for DepthClear {
    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let depth = graph.transient(
            nara_render_core::gpu::GraphResourceKey::new("test.world-ui", "depth"),
            PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                ..PooledTextureDescriptor::target(graph.extent(), wgpu::TextureFormat::Depth32Float)
            },
        );
        let id = PassId("test.world-ui.clear");
        if matches!(view.load, ViewLoadOp::Clear(_)) {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                id,
                nara_render_core::gpu::ViewStepId::new("depth_clear"),
                &[],
                &[depth, color],
            );
            graph.set_scene_color(color);
        } else {
            graph.add_pass(
                id,
                nara_render_core::gpu::ViewStepId::new("depth_clear"),
                &[],
                &[depth],
            );
        }
        graph.set_view_depth(depth);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        _: nara_render_core::gpu::ViewStepId,
        pass: nara_render_core::gpu::ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let depth = pass
            .write(nara_render_core::gpu::GraphResourceKey::new(
                "test.world-ui",
                "depth",
            ))?
            .target;
        let color = if matches!(view.load, ViewLoadOp::Clear(_)) {
            Some(wgpu::RenderPassColorAttachment {
                view: pass
                    .write(nara_render_core::gpu::GraphResourceKey::SCENE_COLOR)?
                    .target
                    .view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })
        } else {
            None
        };
        let _pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("test.world-ui.clear"),
                color_attachments: &[color],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth.view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        Ok(())
    }
}
