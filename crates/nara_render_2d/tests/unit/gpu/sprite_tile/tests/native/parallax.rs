use nara_app::App;
use nara_render_core::{
    RenderFrameBuilder, RenderFrameTarget, RenderImageTargets, RenderPlugin, WorldCanvas,
    WorldInputMapping2d, image::ImagePreparePlugin,
    runtime_integration::publish_presented_world_frame,
};
use nara_render_data::{ParallaxLayer2d, Pickable2d};
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform};
use nara_window::{PrimaryWindowId, Window, WindowId, WindowResolution};

use crate::{
    Camera, FlatViewPlugin,
    sprite::Sprite,
    sprite_render::SpriteRenderPlugin,
    tilemap::{TileCell, TileCoord, TileIndex, Tilemap},
};
use nara_picking::RayPickQuery2d;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_parallax_presents_split_window_and_rtt_with_resident_tiles() {
    let harness = NativeSceneTest::new();
    parallax_probe(harness, Projection::TileUniform, "uniform");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_parallax_immediates_follow_split_window_and_rtt() {
    let harness = NativeSceneTest::with_optional_immediates(TILE_VIEW_BYTES);
    let context = harness.renderer.context();
    let device = context.device();
    let immediates = device.features().contains(wgpu::Features::IMMEDIATES)
        && device.limits().max_immediate_size >= TILE_VIEW_BYTES;
    let (projection, label) = if immediates {
        (Projection::TileImmediate, "immediate")
    } else {
        (Projection::TileUniform, "uniform-fallback")
    };
    parallax_probe(harness, projection, label);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_parallax_separates_reused_packets_and_maps_letterboxed_rtt_pixels() {
    let mut harness = NativeSceneTest::new();
    let info = harness.renderer.context().adapter().get_info();
    println!(
        "2D presentation leases on {} ({:?}, {:?})",
        info.name, info.backend, info.device_type
    );
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let first = Window::new("first", WindowResolution::new(8, 4).with_scale_factor(2.0));
    let second = Window {
        id: WindowId::new(2),
        ..first.clone()
    };
    let world = app.world_mut().unwrap();
    let canvas = WorldCanvas::new(2, 2).unwrap();
    world.insert_resource(canvas);
    world.insert_resource(PrimaryWindowId(first.id));
    for window in [&first, &second] {
        world.spawn(window.clone());
        world.spawn(Camera {
            target: RenderTarget::Window(window.id),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 2.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            ..Default::default()
        });
    }
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::rgb(1.0, 0.0, 0.0)),
            Transform::from_xy(1.0e20, -1.0e20),
            ParallaxLayer2d {
                offset: Vec2::new(-0.5, 0.5),
                factor: Vec2::ONE,
            },
            Pickable2d,
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();

    let packets = |index| {
        let mut builder = RenderFrameBuilder::new(
            harness.source,
            index,
            app.world().resource::<ExtractedViews>(),
        );
        builder.primary_window(Some(first.id));
        builder.add_window(&first, false);
        builder.add_window(&second, false);
        builder.build().unwrap()
    };
    let initial = packets(1);
    let later = packets(2);
    let first_packet = &initial.packets()[0];
    let second_packet = &initial.packets()[1];
    let later_first = &later.packets()[0];
    let image = first_packet
        .with_image_target(harness.packet_target)
        .unwrap();
    let attachment = RenderTargetView {
        view: &harness.view,
        format: NativeSceneTest::FORMAT,
        extent: harness.packet_target.extent(),
    };
    let render_window = |renderer: &mut Renderer, world: &World, packet: &RenderFramePacket| {
        let report = renderer
            .render_to_view(
                world,
                &RenderInput::capture(world, packet.clone()),
                attachment,
            )
            .unwrap();
        assert_eq!(report.view_count(packet.target()), 1);
        assert!(report.draw_calls(packet.target()) > 0);
        report.presented_packet(packet.target()).unwrap().clone()
    };
    let first_present = render_window(&mut harness.renderer, app.world(), first_packet);
    let second_present = render_window(&mut harness.renderer, app.world(), second_packet);
    app.world_mut()
        .unwrap()
        .get_mut::<ParallaxLayer2d>(sprite)
        .unwrap()
        .offset
        .x = 0.5;
    app.update_with_delta(Duration::ZERO).unwrap();
    let later_present = render_window(&mut harness.renderer, app.world(), later_first);
    let starts_at = Vec2::new(3.0, 1.0);
    let ends_at = Vec2::new(5.0, 1.0);
    let pick = |world: &World, packet: &RenderFramePacket, stamp, point| {
        RayPickQuery2d::pick_presented_pointer(
            world,
            packet.target().logical_id(),
            stamp,
            packet.views()[0].id,
            point,
        )
        .map(|hit| hit.entity)
    };
    let world = app.world_mut().unwrap();
    harness
        .renderer
        .passes_mut()
        .on_presented(world, &first_present)
        .unwrap();
    assert_eq!(
        pick(
            world,
            &first_present,
            first_present.presentation_stamp(),
            starts_at
        ),
        Some(sprite)
    );
    assert_eq!(
        pick(
            world,
            &later_present,
            later_present.presentation_stamp(),
            ends_at
        ),
        None
    );
    for present in [&second_present, &later_present, &first_present] {
        harness
            .renderer
            .passes_mut()
            .on_presented(world, present)
            .unwrap();
    }
    assert_eq!(
        pick(
            world,
            &second_present,
            second_present.presentation_stamp(),
            starts_at
        ),
        Some(sprite)
    );
    assert_eq!(
        pick(
            world,
            &later_present,
            later_present.presentation_stamp(),
            ends_at
        ),
        Some(sprite)
    );
    assert_eq!(
        pick(
            world,
            &first_present,
            first_present.presentation_stamp(),
            starts_at
        ),
        None
    );

    world.get_mut::<ParallaxLayer2d>(sprite).unwrap().offset.x = -0.5;
    app.update_with_delta(Duration::ZERO).unwrap();
    let render_image = |renderer: &mut Renderer, world: &World| {
        let (lease, report) = renderer
            .render_to_image(world, &RenderInput::capture(world, image.clone()))
            .unwrap();
        assert_eq!(
            lease.presentation_stamp(),
            report.presentation_stamp(image.target())
        );
        lease
    };
    let world = app.world_mut().unwrap();
    let first_lease = render_image(&mut harness.renderer, world);
    let old = first_lease.presentation_stamp().unwrap();
    assert_eq!(pick(world, &image, old, starts_at), Some(sprite));
    assert_eq!(pick(world, &image, old, Vec2::new(1.0, 1.0)), None);
    assert_eq!(pick(world, &image, old, Vec2::new(6.0, 1.0)), None);
    let unrelated = render_window(&mut harness.renderer, world, second_packet);
    harness
        .renderer
        .passes_mut()
        .on_presented(world, &unrelated)
        .unwrap();
    assert_eq!(pick(world, &image, old, starts_at), Some(sprite));
    let mut abandoned = None;
    for _ in 0..nara_render_core::gpu::RenderPassRegistry::MAX_RETAINED_IMAGE_OUTPUTS {
        let target = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            harness.packet_target.extent(),
        )
        .unwrap();
        let packet = first_packet.with_image_target(target).unwrap();
        let (lease, report) = harness
            .renderer
            .render_to_image(world, &RenderInput::capture(world, packet.clone()))
            .unwrap();
        let stamp = lease.presentation_stamp().unwrap();
        assert_eq!(pick(world, &packet, stamp, starts_at), Some(sprite));
        abandoned.get_or_insert((packet, stamp));
        drop(lease);
        harness
            .renderer
            .context()
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission),
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
        harness.renderer.poll_gpu().unwrap();
    }
    let (abandoned, abandoned_stamp) = abandoned.unwrap();
    assert_eq!(pick(world, &abandoned, abandoned_stamp, starts_at), None);
    assert_eq!(pick(world, &image, old, starts_at), Some(sprite));
    world.get_mut::<ParallaxLayer2d>(sprite).unwrap().offset.x = 0.5;
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    let second_lease = render_image(&mut harness.renderer, world);
    let new = second_lease.presentation_stamp().unwrap();
    assert_eq!(old.extracted(), new.extracted());
    assert!(old.submission_id < new.submission_id);
    assert_eq!(pick(world, &image, old, starts_at), None);
    assert_eq!(pick(world, &image, old, ends_at), None);
    assert_eq!(pick(world, &image, new, starts_at), None);
    assert_eq!(pick(world, &image, new, ends_at), Some(sprite));
    let old_pixels = harness.read_pixels(first_lease.native_texture().unwrap());
    let new_pixels = harness.read_pixels(second_lease.native_texture().unwrap());
    assert_pixel(old_pixels[1][3], RED);
    assert_pixel(old_pixels[1][5], BLACK);
    assert_pixel(new_pixels[1][3], BLACK);
    assert_pixel(new_pixels[1][5], RED);

    let external = harness
        .renderer
        .render_to_view(
            world,
            &RenderInput::capture(world, image.clone()),
            attachment,
        )
        .unwrap();
    let external_stamp = external.presentation_stamp(image.target()).unwrap();
    assert!(new.submission_id < external_stamp.submission_id);
    assert_eq!(pick(world, &image, new, ends_at), None);
    assert_eq!(pick(world, &image, external_stamp, ends_at), Some(sprite));
    harness
        .renderer
        .on_image_invalidated(world, harness.packet_target.image());
    assert_eq!(pick(world, &image, external_stamp, ends_at), None);
    harness.renderer.check_errors().unwrap();
}

fn parallax_probe(mut harness: NativeSceneTest, projection: Projection, label: &str) {
    let adapter = harness.renderer.context().adapter().get_info();
    if std::env::var("NARA_REQUIRE_HARDWARE_GPU").as_deref() == Ok("1") {
        assert_ne!(adapter.device_type, wgpu::DeviceType::Cpu);
    }
    println!(
        "2D parallax ({label}) on {:?} ({}, {:?})",
        adapter.backend, adapter.name, adapter.device_type
    );
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    app.add_plugins((nara_input::InputPlugin, nara_picking::RayPick2dPlugin))
        .unwrap();

    let window = Window::new("parallax", WindowResolution::new(8, 4));
    let authored = Transform::from_xy(50.0, 60.0);
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    world.insert_resource(PrimaryWindowId(window.id));
    world
        .resource_mut::<RenderImageTargets>()
        .insert(harness.packet_target);
    for (order, (target, x, width, center_x)) in [
        (RenderTarget::PrimaryWindow, 0, 4, -2.0),
        (RenderTarget::PrimaryWindow, 4, 4, 2.0),
        (harness.logical_target(), 0, 8, 4.0),
    ]
    .into_iter()
    .enumerate()
    {
        world.spawn((
            Camera {
                target,
                viewport: ViewportRect::new(x, 0, width, 4),
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 4.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                },
                order: order as i32,
                ..Default::default()
            },
            Transform::from_xy(center_x, 0.0),
        ));
    }
    let layer = world
        .spawn((
            authored,
            ParallaxLayer2d {
                factor: Vec2::splat(0.5),
                offset: Vec2::splat(0.5),
            },
        ))
        .id();
    let parent = world.spawn(ChildOf(layer)).id();
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::rgb(1.0, 0.0, 0.0)),
            ChildOf(parent),
            Pickable2d,
        ))
        .id();
    let mut tiles = Tilemap::new(Vec2::ONE);
    tiles.set_cell(
        TileCoord::new(0, 0),
        TileCell::new(TileIndex::new(0)).with_color(Color::rgb(0.0, 1.0, 0.0)),
    );
    world.spawn((tiles, Transform::from_xy(-0.5, -1.5), ChildOf(parent)));

    let attachment = RenderTargetView {
        view: &harness.view,
        format: NativeSceneTest::FORMAT,
        extent: harness.packet_target.extent(),
    };
    let mut rendered_frames = 0;
    harness
        .renderer
        .passes_mut()
        .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap()
        .inspect_draws = Some(assert_resident_parallax_draws);
    let mut previous = None::<RenderFramePacket>;
    for index in 1..=7 {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert_eq!(world.get::<Transform>(layer), Some(&authored));
        assert_eq!(
            world.get::<GlobalTransform>(layer).unwrap().translation(),
            authored.translation
        );

        let mut builder =
            RenderFrameBuilder::new(harness.source, index, world.resource::<ExtractedViews>());
        builder.primary_window(Some(window.id));
        builder.add_window(&window, false);
        builder.add_image_targets(world.resource::<RenderImageTargets>());
        let frame = builder.build().unwrap();
        let [split, rtt] = frame.packets() else {
            panic!("expected one window and one image target")
        };
        assert!(matches!(split.target(), RenderFrameTarget::Window(_)));
        let output = harness
            .renderer
            .render_frame(world, &frame, &[(window.id, attachment)])
            .unwrap();
        assert_eq!(
            harness
                .renderer
                .passes_mut()
                .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
                .unwrap()
                .native
                .as_ref()
                .unwrap()
                .tile_projection,
            projection
        );
        let report = &output.report;
        assert_eq!(report.view_count(split.target()), 2);
        assert_eq!(report.view_count(rtt.target()), 1);
        for (packet, instances) in [(split, 4), (rtt, 2)] {
            assert!(report.includes_target(packet.target()));
            assert_eq!(report.world_instances(packet.target()), instances);
            assert!(report.draw_calls(packet.target()) > 0);
            assert!(report.pass_count(packet.target()) > 0);
        }
        if index == 1 || index == 7 {
            let pixels = harness.read_pixels(&harness.target);
            let [(_, image)] = output.images.as_slice() else {
                panic!("one rendered image")
            };
            let image_pixels = harness.read_pixels(image.native_texture().unwrap());
            assert_parallax_pixels(&pixels, &[3, 5]);
            assert_parallax_pixels(&image_pixels, &[2]);
            if index == 7 {
                dump_pixels(&harness, label, "split", &pixels);
                dump_pixels(&harness, label, "rtt", &image_pixels);
            }
        }
        harness
            .renderer
            .context()
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission.clone()),
                timeout: Some(Duration::from_secs(10)),
            })
            .unwrap();
        rendered_frames += 1;
        assert!(rendered_frames > 0);
        if index > 3 {
            assert_no_native_creates(report.work);
        }
        let split = report.presented_packet(split.target()).unwrap().clone();
        let rtt = report.presented_packet(rtt.target()).unwrap().clone();
        drop(output);
        harness.renderer.poll_gpu().unwrap();
        let split = &split;
        let rtt = &rtt;

        let world = app.world_mut().unwrap();
        harness
            .renderer
            .passes_mut()
            .on_presented(world, split)
            .unwrap();
        {
            let mut history = world.resource_mut::<nara_picking::OriginHistory>();
            let lease = history.lease();
            history.bind_presentation(split, &lease).unwrap();
        }
        publish_presented_world_frame(world, split, Some(WorldInputMapping2d::identity()));
        for (packet, view, x, miss) in [
            (split, &split.views()[0], 3.5, 1.5),
            (split, &split.views()[1], 5.5, 7.5),
            (rtt, &rtt.views()[0], 2.5, 4.5),
        ] {
            let pick = |x, stamp| {
                RayPickQuery2d::pick_presented_pointer(
                    world,
                    packet.target().logical_id(),
                    stamp,
                    view.id,
                    Vec2::new(x, 1.5),
                )
            };
            let stamp = packet.presentation_stamp();
            let hit = pick(x, stamp).expect("presented red sprite at this pixel");
            assert_eq!(hit.entity, sprite);
            assert_eq!(hit.camera, view.camera_entity);
            assert_eq!(hit.view, view.id);
            assert!(pick(miss, stamp).is_none());
            if let Some(previous) = &previous {
                assert!(pick(x, previous.presentation_stamp()).is_none());
            }
        }
        assert!(
            RayPickQuery2d::pick_presented_pointer(
                world,
                rtt.target().logical_id(),
                rtt.presentation_stamp(),
                split.views()[0].id,
                Vec2::new(3.5, 1.5),
            )
            .is_none()
        );
        if index == 7 {
            let mut targets = world.resource_mut::<RenderImageTargets>();
            targets.remove(harness.packet_target.image());
            targets.insert(harness.packet_target);
            assert!(
                RayPickQuery2d::pick_presented_pointer(
                    world,
                    rtt.target().logical_id(),
                    rtt.presentation_stamp(),
                    rtt.views()[0].id,
                    Vec2::new(2.5, 1.5),
                )
                .is_none()
            );
        }
        previous = Some(split.clone());
    }
    assert_eq!(rendered_frames, 7);

    let split = previous.unwrap();
    let camera = split.views()[0].camera_entity;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(camera)
        .unwrap()
        .translation
        .x += 32.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let report = harness
        .renderer
        .render_to_view(
            world,
            &RenderInput::capture(world, split.clone()),
            attachment,
        )
        .unwrap();
    assert_eq!(report.world_instances(split.target()), 4);
    assert_parallax_pixels(&harness.read_pixels(&harness.target), &[3, 5]);
    let split = report.presented_packet(split.target()).unwrap().clone();
    harness
        .renderer
        .passes_mut()
        .on_presented(world, &split)
        .unwrap();
    {
        let mut history = world.resource_mut::<nara_picking::OriginHistory>();
        let lease = history.lease();
        history.bind_presentation(&split, &lease).unwrap();
    }
    publish_presented_world_frame(world, &split, Some(WorldInputMapping2d::identity()));
    let points = [Vec2::new(3.5, 1.5), Vec2::new(5.5, 1.5)];
    app.world_mut()
        .unwrap()
        .get_mut::<ParallaxLayer2d>(layer)
        .unwrap()
        .offset
        .x -= 1.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    for (view, point) in split.views().iter().zip(points) {
        let world = app.world();
        assert_eq!(
            RayPickQuery2d::pick_presented_pointer(
                world,
                split.target().logical_id(),
                split.presentation_stamp(),
                view.id,
                point,
            )
            .unwrap()
            .entity,
            sprite
        );
    }
    assert_plugin_picks(&mut app, &split, points, sprite);
}

fn assert_resident_parallax_draws(
    sprites: &SpriteBatches,
    prepared: &[PreparedView],
    frame: &RenderFramePacket,
    projection: Projection,
) {
    for (index, view) in prepared.iter().enumerate() {
        let extraction_index = frame.extraction_view_index(index).unwrap();
        let tile = sprites
            .for_view(extraction_index)
            .find(|batch| batch.kind == SpriteBatchKind::Tilemap)
            .unwrap();
        assert!(tile.tile_chunk.is_some());
        assert_eq!(view.draws.len(), 2);
        let draw = view
            .draws
            .iter()
            .find(|draw| draw.projection != Projection::Clip)
            .expect("the resident tile was encoded");
        assert_eq!(draw.projection, projection);
        assert_eq!(
            draw.view_binding.is_some(),
            projection == Projection::TileUniform
        );
        assert_eq!(
            draw.immediates.is_some(),
            projection == Projection::TileImmediate
        );
    }
}

fn assert_parallax_pixels(pixels: &[[[u8; 4]; 8]; 4], columns: &[usize]) {
    for (y, row) in pixels.iter().enumerate() {
        for (x, &pixel) in row.iter().enumerate() {
            let expected = match (y, columns.contains(&x)) {
                (1, true) => RED,
                (2, true) => GREEN,
                _ => BLACK,
            };
            assert_pixel(pixel, expected);
        }
    }
}

fn dump_pixels(
    harness: &NativeSceneTest,
    projection: &str,
    name: &str,
    pixels: &[[[u8; 4]; 8]; 4],
) {
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let backend = harness.renderer.context().adapter().get_info().backend;
        let path = std::path::PathBuf::from(directory).join(format!(
            "parallax-{name}-{}-{projection}-8x4.rgba",
            backend.to_str(),
        ));
        std::fs::write(path, bytemuck::cast_slice(pixels)).unwrap();
    }
}

fn assert_plugin_picks(
    app: &mut App,
    split: &RenderFramePacket,
    points: [Vec2; 2],
    sprite: nara_ecs::Entity,
) {
    use nara_ecs::bevy_ecs::message::Messages;
    use nara_input::{
        ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPointerId, InputSeatId,
        InputWindowId, MouseButton,
    };

    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<InputEdge>>()
        .write_batch(points.into_iter().flat_map(|position| {
            [
                ButtonTransitionPhase::Pressed,
                ButtonTransitionPhase::Released,
            ]
            .map(|phase| {
                InputEdge::new(
                    InputWindowId::PRIMARY,
                    InputSeatId::PRIMARY,
                    InputEdgeKind::PointerButton {
                        pointer: InputPointerId::PRIMARY,
                        button: MouseButton::Left,
                        phase,
                        position: Some(position),
                    },
                )
            })
        }));
    app.update_with_delta(Duration::ZERO).unwrap();
    let hits: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<nara_picking::PointerPickEvent2d>>()
        .drain()
        .filter_map(|event| match event {
            nara_picking::PointerPickEvent2d::Down { pick, .. } => Some(pick.hit),
            _ => None,
        })
        .collect();
    assert_eq!(hits.len(), 2);
    for (hit, view) in hits.iter().zip(split.views()) {
        assert_eq!(hit.entity, sprite);
        assert_eq!(hit.view, view.id);
    }
}
