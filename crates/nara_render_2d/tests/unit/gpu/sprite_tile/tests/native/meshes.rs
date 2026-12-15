use crate::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin};
use crate::sprite::Sprite;
use nara_app::RuntimeInstance;
use nara_asset::AssetPlugin;
use nara_render_core::image::ImagePlugin;
use nara_scene::spatial::Transform2d;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_mesh_uses_sprite_painter_order_texture_and_revision_cache() {
    let mut harness = NativeSceneTest::new();
    let mut app = visual::sprite_scene(&harness, Color::BLACK);
    app.add_plugins((AssetPlugin, ImagePlugin, Mesh2dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let size = Vec2::new(8.0, 4.0);
    let geometry = nara_asset::allocate_anonymous_handle().unwrap();
    let texture = nara_asset::allocate_anonymous_handle().unwrap();
    let red = Color::rgb(1.0, 0.0, 0.0);
    world.spawn((
        Sprite::from_color(size, red),
        Transform2d::IDENTITY.with_z(-1.0),
    ));
    world.spawn((
        Sprite::from_color(size * Vec2::new(0.5, 1.0), red),
        Transform2d::from_xy(2.0, 0.0).with_z(1.0),
    ));
    world.resource_mut::<Assets<Mesh2dAsset>>().insert(
        geometry,
        Mesh2dAsset::try_rect(size, [0.0, 1.0, 0.0, 0.5]).unwrap(),
    );
    let mut images = Assets::default();
    let mut states = AssetStates::default();
    publish_pixel(
        &mut images,
        &mut states,
        texture,
        ImageColorSpace::Linear,
        [0, 255, 255, 255],
    );
    world.insert_resource(images);
    world.insert_resource(states);
    world.spawn((
        Mesh2d {
            texture: Some(texture.into()),
            tint: Color::rgba(1.0, 0.5, 1.0, 1.0),
            ..Mesh2d::new(geometry)
        },
        Transform2d::IDENTITY,
    ));

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let capture = |harness: &mut NativeSceneTest, runtime: &RuntimeInstance| {
        let world = runtime.world();
        harness.capture(world, world.resource::<ExtractedViews>())
    };
    let frame = capture(&mut harness, &runtime);
    assert_eq!(frame.sprite_batches().next().unwrap().instances.len(), 2);
    let (pixels, _) = harness.draw_pixels(&frame);
    if let Some(path) = std::env::var_os("NARA_MESH2D_READBACK") {
        std::fs::write(path, bytemuck::bytes_of(&pixels)).unwrap();
    }
    for row in pixels {
        for [r, g, b, a] in row[..4].iter().copied() {
            assert!(r.abs_diff(128) <= 1 && g.abs_diff(64) <= 1);
            assert_eq!([b, a], [0, 255]);
        }
        assert_eq!(row[4..], [RED; 4]);
    }
    let (_, warm) = harness.draw(&frame);
    assert_no_native_creates(warm);

    runtime
        .apply_command(move |world: &mut World| {
            world.resource_mut::<Assets<Mesh2dAsset>>().insert(
                geometry,
                Mesh2dAsset::try_rect(size, [0.0, 0.0, 1.0, 1.0]).unwrap(),
            );
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let frame = capture(&mut harness, &runtime);
    let (pixels, revised) = harness.draw(&frame);
    assert_eq!(pixels, [[BLUE; 4], [RED; 4]]);
    assert_eq!(revised.created_buffer_calls, 2);
    let (_, warm) = harness.draw(&frame);
    assert_no_native_creates(warm);
    runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_meshes_read_each_render_target_before_the_window_draw() {
    use crate::{Camera2d, Camera2dPlugin, sprite_render::SpriteRenderPlugin};
    use nara_app::App;
    use nara_render_core::{
        RenderFrameBuilder, RenderImageTargets, RenderPlugin, image::ImagePreparePlugin,
    };
    use nara_render_data::{MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, RenderLayers};
    use nara_scene::spatial::SpatialPlugin;
    use nara_window::{PrimaryWindowId, Window, WindowResolution};

    let mut harness = NativeSceneTest::new();
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        AssetPlugin,
        ImagePlugin,
        RenderPlugin::default(),
        Camera2dPlugin,
        ImagePreparePlugin,
        Mesh2dPlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let window = Window::new("mesh render targets", WindowResolution::new(8, 4));
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    world.insert_resource(PrimaryWindowId(window.id));
    world.spawn((
        Camera2d::default().with_viewport_height(4.0),
        Transform2d::IDENTITY,
    ));
    let extent = harness.packet_target.extent();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    for (packet, color) in [(harness.packet_target, Color::RED), (image, Color::GREEN)] {
        world.resource_mut::<RenderImageTargets>().insert(packet);
        world.spawn((
            Camera2d::default()
                .with_target(RenderTarget::Image(packet.image()))
                .with_clear_color(color),
            RenderLayers::NONE,
            Transform2d::IDENTITY,
        ));
    }
    let size = Vec2::splat(4.0);
    let mesh =
        nara_asset::add_asset(world, Mesh2dAsset::try_rect(size, Color::WHITE).unwrap()).unwrap();
    world.spawn((
        Mesh2d::new(mesh).with_texture(harness.packet_target.image()),
        Transform2d::from_xy(-2.0, 0.0),
    ));
    world.spawn((
        MultiMesh2d {
            instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default()]).unwrap(),
            texture: Some(image.image().into()),
            ..MultiMesh2d::default().rect(size)
        },
        Transform2d::from_xy(2.0, 0.0),
    ));

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let mut builder =
        RenderFrameBuilder::new(harness.source, 1, world.resource::<ExtractedViews>());
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    builder.add_image_targets(world.resource::<RenderImageTargets>());
    let frame = builder.build().unwrap();
    let attachment = RenderTargetView {
        view: &harness.view,
        format: NativeSceneTest::FORMAT,
        extent,
    };
    let output = harness
        .renderer
        .render_frame(world, &frame, &[(window.id, attachment)])
        .unwrap();
    assert_eq!(output.images.len(), 2);
    for row in harness.read_pixels(&harness.target) {
        assert_eq!(row[..4], [RED; 4]);
        assert_eq!(row[4..], [GREEN; 4]);
    }
    harness.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn presented_pointer_presses_follow_interleaved_mesh_and_sprite_draws() {
    use crate::{Camera2d, Camera2dPlugin, sprite_render::SpriteRenderPlugin};
    use nara_app::App;
    use nara_ecs::bevy_ecs::message::Messages;
    use nara_input::{
        ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPlugin, InputPointerId, InputSeatId,
        InputWindowId, MouseButton,
    };
    use nara_picking::PointerPickEvent2d;
    use nara_picking::RayPick2dPlugin;
    use nara_picking::RayPickQuery2d;
    use nara_render_core::{
        RenderFrameBuilder, RenderPlugin, WorldInputMapping2d, image::ImagePreparePlugin,
        runtime_integration::publish_presented_world_frame,
    };
    use nara_render_data::Pickable2d;
    use nara_scene::spatial::SpatialPlugin;
    use nara_window::{PrimaryWindowId, Window, WindowResolution};

    let mut harness = NativeSceneTest::new();
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        InputPlugin,
        RayPick2dPlugin,
        AssetPlugin,
        ImagePlugin,
        Mesh2dPlugin,
        RenderPlugin::default(),
        Camera2dPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let window = Window {
        resolution: WindowResolution::new(8, 4),
        focused: true,
        ..Default::default()
    };
    let target = RenderTarget::Window(window.id);
    let world = app.world_mut().unwrap();
    world.insert_resource(PrimaryWindowId(window.id));
    world.spawn(window.clone());
    world.spawn(Camera2d {
        target,
        viewport_height: 4.0,
        clear_color: Some(Color::BLACK),
        ..Default::default()
    });
    let bottom = world
        .spawn((
            Sprite::from_color(Vec2::new(8.0, 4.0), Color::rgb(1.0, 0.0, 0.0)),
            Transform2d::IDENTITY.with_z(-1.0),
            Pickable2d,
        ))
        .id();
    let top = world
        .spawn((
            Sprite::from_color(Vec2::new(4.0, 4.0), Color::rgb(0.0, 0.0, 1.0)),
            Transform2d::from_xy(2.0, 0.0).with_z(1.0),
            Pickable2d,
        ))
        .id();
    let geometry = nara_asset::allocate_anonymous_handle().unwrap();
    world.resource_mut::<Assets<Mesh2dAsset>>().insert(
        geometry,
        Mesh2dAsset::convex_polygon(
            &[
                Vec2::new(-4.0, -2.0),
                Vec2::new(4.0, -2.0),
                Vec2::new(-4.0, 2.0),
            ],
            [0.0, 1.0, 0.0, 1.0],
        )
        .unwrap(),
    );
    let mesh = world
        .spawn((
            Mesh2d {
                alpha_mode: AlphaMode::Opaque,
                ..Mesh2d::new(geometry)
            },
            Transform2d::IDENTITY,
            Pickable2d,
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let batches = world.resource::<SpriteBatches>();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches.total_instances(), 2);
    let mut builder =
        RenderFrameBuilder::new(harness.source, 1, world.resource::<ExtractedViews>());
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    let frame = builder.build().unwrap();
    let packet = &frame.packets()[0];
    let report = harness
        .renderer
        .render_to_view(
            world,
            &RenderInput::capture(world, packet.clone()),
            RenderTargetView {
                view: &harness.view,
                format: NativeSceneTest::FORMAT,
                extent: harness.packet_target.extent(),
            },
        )
        .unwrap();
    let pixels = harness.read_pixels(&harness.target);
    assert_eq!(pixels[2][1], GREEN);
    assert_eq!(pixels[0][1], RED);
    assert_eq!(pixels[3][5], BLUE);
    let presented = report.presented_packet(packet.target()).unwrap();
    let world = app.world_mut().unwrap();
    harness
        .renderer
        .passes_mut()
        .on_presented(world, presented)
        .unwrap();
    publish_presented_world_frame(world, presented, Some(WorldInputMapping2d::identity()));

    let checks = [
        (Vec2::new(1.5, 2.5), mesh),
        (Vec2::new(1.5, 0.5), bottom),
        (Vec2::new(5.5, 3.5), top),
    ];
    // The submitted mesh geometry remains authoritative after an asset and pose edit.
    world.resource_mut::<Assets<Mesh2dAsset>>().insert(
        geometry,
        Mesh2dAsset::try_rect(Vec2::ONE, [1.0; 4]).unwrap(),
    );
    *world.get_mut::<Transform2d>(mesh).unwrap() = Transform2d::from_xy(100.0, 100.0);
    for (position, entity) in checks {
        assert_eq!(
            RayPickQuery2d::pick_presented_pointer(
                world,
                target,
                presented.presentation_stamp(),
                presented.views()[0].id,
                position
            )
            .unwrap()
            .entity,
            entity
        );
        for phase in [
            ButtonTransitionPhase::Pressed,
            ButtonTransitionPhase::Released,
        ] {
            world
                .resource_mut::<Messages<InputEdge>>()
                .write(InputEdge::new(
                    InputWindowId::PRIMARY,
                    InputSeatId::PRIMARY,
                    InputEdgeKind::PointerButton {
                        pointer: InputPointerId::PRIMARY,
                        button: MouseButton::Left,
                        phase,
                        position: Some(position),
                    },
                ));
        }
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let hits: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<PointerPickEvent2d>>()
        .drain()
        .filter_map(|event| match event {
            PointerPickEvent2d::Down { pick, .. } => Some(pick.hit.entity),
            _ => None,
        })
        .collect();
    assert_eq!(hits, checks.map(|(_, entity)| entity));
}
