use std::convert::Infallible;

use nara_app::{App, RealTime, RuntimeInstance};
use nara_core::{Color, Mat3, Mat4};
use nara_ecs::Entity;
use nara_window::{PrimaryWindowId, Window, WindowId};

use nara_render_frame::{
    ClearColor, ExtractedView, ExtractedViews, MAX_VIEWS_PER_TARGET, RenderFramePacketError,
    RenderImage2d, RenderImagePacket, RenderImageTargets, RenderTarget, RenderViewId,
    ViewDimension, ViewLoadOp, ViewMapping2d, ViewMapping3d, ViewportRect, WorldCanvas,
    build_render_frame_packet, plugin, view::AdditionalViews,
};

#[test]
fn mixed_views_are_sorted_and_each_physical_target_is_initialized() {
    let canvas = WorldCanvas::new(320, 180).unwrap();
    let viewport = ViewportRect::from_extent(canvas.extent()).unwrap();
    let primary = WindowId::new(25);
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut app = App::new();
    app.add_plugins(plugin(Some(canvas))).unwrap();
    app.insert_resource(PrimaryWindowId(primary)).unwrap();
    app.insert_resource(ClearColor(Color::WHITE)).unwrap();
    let world = app.world_mut().unwrap();
    let camera_entity = world.spawn_empty().id();
    let image_target = RenderImagePacket::new(image, canvas.extent()).unwrap();
    world
        .resource_mut::<RenderImageTargets>()
        .insert(image_target);
    let window_2d = ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Window(primary),
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 180.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Load,
    };
    let image_2d = ExtractedView {
        id: window_2d.id.subview(0),
        target: RenderTarget::Image(image),
        order: -1,
        ..window_2d
    };
    let window_3d = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        target: RenderTarget::PrimaryWindow,
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        ..window_2d
    };
    let explicit_clear = ExtractedView {
        id: window_2d.id.subview(1),
        order: 1,
        load: ViewLoadOp::Clear(Color::BLACK),
        ..window_2d
    };
    let mut contributions = world.resource_mut::<AdditionalViews>();
    contributions
        .capture(ViewDimension::TwoD, |views| {
            views.extend([window_2d, explicit_clear, image_2d]);
            Ok::<_, Infallible>(())
        })
        .unwrap();
    contributions
        .capture(ViewDimension::ThreeD, |views| {
            views.push(window_3d);
            Ok::<_, Infallible>(())
        })
        .unwrap();

    app.update().unwrap();
    let extracted = app.world().resource::<ExtractedViews>();
    assert_eq!(
        extracted.as_slice(),
        &[
            ExtractedView {
                load: ViewLoadOp::Clear(Color::WHITE),
                ..image_2d
            },
            ExtractedView {
                load: ViewLoadOp::Clear(Color::WHITE),
                ..window_3d
            },
            window_2d,
            explicit_clear,
        ]
    );
    assert_eq!(extracted.world_canvas(), Some(canvas));
    assert_eq!(extracted.image_targets().get(image), Some(image_target));
    assert_eq!(
        extracted.captured_time().unwrap().real(),
        *app.world().resource::<RealTime>()
    );

    let previous = extracted.clone();
    let mut contributions = app.world_mut().unwrap().resource_mut::<AdditionalViews>();
    assert_eq!(
        contributions.capture(ViewDimension::ThreeD, |views| {
            views.push(window_3d);
            Err(())
        }),
        Err(())
    );
    app.update().unwrap();
    assert_eq!(app.world().resource::<ExtractedViews>(), &previous);

    app.world_mut()
        .unwrap()
        .resource_mut::<AdditionalViews>()
        .capture(ViewDimension::ThreeD, |_| Ok::<_, Infallible>(()))
        .unwrap();
    app.update().unwrap();
    let extracted = app.world().resource::<ExtractedViews>();
    assert_eq!(extracted.len(), 3);
    assert_eq!(extracted.as_slice()[1].id, window_2d.id);
    assert_eq!(
        extracted.as_slice()[1].load,
        ViewLoadOp::Clear(Color::WHITE)
    );
}

#[test]
fn presented_and_captured_rays_use_the_origin_frozen_with_the_extracted_views() {
    use nara_core::{Vec2, Vec3};
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_render_frame::{
        RenderFrameBuilder, WorldInputMapping2d, WorldPointer,
        runtime_integration::publish_presented_world_frame,
    };

    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();
    let mut app = App::new();
    app.add_plugins(plugin(None)).unwrap();
    let window = Window::default();
    let viewport = ViewportRect::new(
        0,
        0,
        window.resolution.physical_width,
        window.resolution.physical_height,
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let world_origin_offset = [60_000.0, 4.0, -50_000.0];

    world.spawn(window.clone());
    let view = ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn_empty().id(),
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let mut additional = world.resource_mut::<AdditionalViews>();
    additional.set_world_origin_offset(world_origin_offset);
    additional
        .capture(ViewDimension::ThreeD, |views| {
            views.push(view);
            Ok::<_, Infallible>(())
        })
        .unwrap();
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    let current_origin = [60_016.0, 4.0, -50_000.0];
    world
        .resource_mut::<AdditionalViews>()
        .set_world_origin_offset(current_origin);

    let extracted = world.resource::<ExtractedViews>();
    let direct = build_render_frame_packet(generation, 1, Some(window.id), [&window], extracted)
        .unwrap()
        .unwrap();
    let mut builder = RenderFrameBuilder::new(generation.into(), 2, extracted);
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    let batch = builder.build().unwrap();
    let packet = &batch.packets()[0];
    for packet in [&direct, packet] {
        assert_eq!(packet.world_origin_offset(), world_origin_offset);
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            packet.target().extent(),
        )
        .unwrap();
        assert_eq!(
            packet
                .with_image_target(image)
                .unwrap()
                .world_origin_offset(),
            world_origin_offset
        );
        publish_presented_world_frame(world, packet, Some(WorldInputMapping2d::identity()));
        let center = Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        ) / (2.0 * window.resolution.scale_factor as f32);
        let window_id = window.id;
        let (ray, captured, presented) = world
            .run_system_once(move |pointer: WorldPointer| {
                let ray = pointer.ray_3d(window_id, center).unwrap();
                (
                    ray,
                    pointer.captured_ray_3d(window_id, view.id, center).unwrap(),
                    pointer.world_origin_offset(ray).unwrap(),
                )
            })
            .unwrap();
        assert_eq!(ray, captured);
        assert_eq!(presented, world_origin_offset);
        assert_eq!(ray.ray.origin(), Vec3::Z);
        assert_eq!(
            ray.ray_in_world_origin(presented, current_origin)
                .unwrap()
                .origin(),
            Vec3::new(-16.0, 0.0, 1.0)
        );
    }
}

#[test]
fn packet_rejects_invalid_view_lists() {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let window = Window::default();
    let viewport = ViewportRect::new(
        0,
        0,
        window.resolution.physical_width,
        window.resolution.physical_height,
    )
    .unwrap();
    let first = ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 720.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let later = ExtractedView {
        id: first.id.subview(0),
        order: 1,
        ..first
    };
    let other_window = WindowId::new(2);
    let cases = [
        (
            vec![ExtractedView {
                load: ViewLoadOp::Load,
                ..first
            }],
            RenderFramePacketError::UninitializedTarget,
        ),
        (
            vec![first, later, first],
            RenderFramePacketError::DuplicateViewId { id: first.id },
        ),
        (vec![later, first], RenderFramePacketError::UnorderedViews),
        (
            vec![
                first,
                ExtractedView {
                    target: RenderTarget::Window(other_window),
                    ..later
                },
            ],
            RenderFramePacketError::MixedRenderTargets,
        ),
        (
            vec![ExtractedView {
                target: RenderTarget::Window(other_window),
                ..first
            }],
            RenderFramePacketError::TargetWindowMismatch {
                window_id: other_window,
            },
        ),
        (
            vec![ExtractedView {
                viewport: ViewportRect::new(1, 0, 1280, 720).unwrap(),
                ..first
            }],
            RenderFramePacketError::ViewportOutsideTarget,
        ),
        (
            vec![first; MAX_VIEWS_PER_TARGET + 1],
            RenderFramePacketError::TooManyViews {
                actual: MAX_VIEWS_PER_TARGET + 1,
                maximum: MAX_VIEWS_PER_TARGET,
            },
        ),
    ];
    for (manual, error) in cases {
        let mut views = ExtractedViews::default();
        for view in manual {
            views.push(view);
        }
        assert_eq!(
            build_render_frame_packet(runtime.generation(), 1, None, [&window], &views),
            Err(error)
        );
    }
    runtime.finish().unwrap();
}

#[test]
fn automatic_canvas_withdraws_and_preserves_explicit_configuration() {
    use nara_render_frame::{PixelArtPreset2d, view_values::CameraCanvasInputs};
    let mut app = App::new();
    app.add_plugins(plugin(None)).unwrap();
    let preset = PixelArtPreset2d::default().with_nearest_sampling(false);
    let inputs = CameraCanvasInputs {
        failed: false,
        declarations: vec![(Entity::PLACEHOLDER, RenderTarget::PrimaryWindow, preset)],
    };
    app.insert_resource(inputs).unwrap();
    app.update().unwrap();
    let canvas = app
        .world()
        .resource::<nara_render_frame::CanvasCandidate>()
        .canvas()
        .unwrap();
    assert!(!app.world().contains_resource::<WorldCanvas>());
    assert_eq!(canvas.sampling(), preset.display_sampling());
    assert_eq!(canvas.bar_color(), Color::BLACK);
    app.world_mut()
        .unwrap()
        .resource_mut::<CameraCanvasInputs>()
        .declarations
        .clear();
    app.update().unwrap();
    assert!(!app.world().contains_resource::<WorldCanvas>());
    let explicit = WorldCanvas::from_pixel_art(preset)
        .unwrap()
        .with_bar_color(Color::WHITE)
        .unwrap();
    app.world_mut().unwrap().insert_resource(explicit);
    app.update().unwrap();
    assert_eq!(*app.world().resource::<WorldCanvas>(), explicit);
}
#[test]
fn overrides_cannot_cross_frame_generations() {
    let id = RenderViewId::try_acquire().unwrap();
    let mut values = nara_render_frame::ViewOverrides::default();
    values.begin(2);
    values.insert(id, 45);
    assert!(values.commit(2));
    assert_eq!(values.get_at(2, id), Some(&45));
    assert_eq!(values.get_at(3, id), None);
    values.begin(3);
    assert_eq!(values.get(id), Some(&45));
    assert!(values.commit(3));
    assert_eq!(values.get(id), None);
}

#[test]
fn packets_keep_frozen_overrides_across_failure_and_later_submissions() {
    use nara_render_frame::{
        RenderFrameSourceGeneration, RenderLayerMask, ViewOverrides,
        build_image_render_frame_packet, view_values::OverrideSnapshot,
    };
    let mut world = nara_ecs::World::new();
    world.init_resource::<ViewOverrides<u32>>();
    let id = RenderViewId::try_acquire().unwrap();
    let target = RenderImage2d::allocate_handle().unwrap();
    let viewport = ViewportRect::new(0, 0, 10, 10).unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let capture = |world: &mut nara_ecs::World, generation| {
        let mut values = world.resource_mut::<ViewOverrides<u32>>();
        values.begin(generation);
        values.insert(id, generation as u32);
        let mut snapshot = OverrideSnapshot::new(generation);
        snapshot.capture(&values);
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            id,
            Entity::PLACEHOLDER,
            RenderLayerMask::ALL,
            RenderTarget::Image(target),
            viewport,
            ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            0,
            Some(Color::WHITE),
        ));
        views.set_overrides(snapshot);
        build_image_render_frame_packet(
            source,
            generation,
            &views,
            RenderImagePacket::new(target, viewport.extent()).unwrap(),
        )
        .unwrap()
        .unwrap()
    };
    let first = capture(&mut world, 1);
    assert_eq!(first.views()[0].view_layers, RenderLayerMask::ALL);
    first.finish_submission(&mut world, true);
    let failed = capture(&mut world, 2);
    failed.finish_submission(&mut world, false);
    failed.finish_submission(&mut world, true);
    assert_eq!(world.resource::<ViewOverrides<u32>>().get(id), Some(&1));
    assert_eq!(world.resource::<ViewOverrides<u32>>().pending(id), None);
    let third = capture(&mut world, 3);
    third.finish_submission(&mut world, true);
    assert_eq!(world.resource::<ViewOverrides<u32>>().get(id), Some(&3));
    assert_eq!(first.view_override::<u32>(id), Some(&1));
    assert_eq!(third.view_override::<u32>(id), Some(&3));
}

#[test]
fn merged_view_snapshot_only_publishes_after_successful_presentation() {
    use nara_app::CoreStage;
    use nara_ecs::{IntoScheduleConfigs, Res, ResMut};
    use nara_render_frame::{
        ViewOverrides, WorldInputMapping2d,
        runtime_integration::publish_presented_world_frame,
        view_values::{CameraCanvasSet, MergedCameraViews, OverrideSnapshot},
    };
    let mut app = App::new();
    app.add_plugins(plugin(None)).unwrap();
    let window = Window::default();
    let id = RenderViewId::try_acquire().unwrap();
    let camera = app.world_mut().unwrap().spawn_empty().id();
    let view = ExtractedView::from_camera(
        id,
        camera,
        Default::default(),
        RenderTarget::PrimaryWindow,
        ViewportRect::new(0, 0, 16, 16).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        Some(Color::BLACK),
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<AdditionalViews>()
        .extend(ViewDimension::ThreeD, [view]);
    app.init_resource::<ViewOverrides<u64>>().unwrap();
    app.add_systems(
        CoreStage::Extract,
        (move |merged: Res<MergedCameraViews>,
               mut values: ResMut<ViewOverrides<u64>>,
               mut snapshot: ResMut<OverrideSnapshot>| {
            values.begin(merged.generation);
            values.insert(id, merged.generation);
            *snapshot = OverrideSnapshot::new(merged.generation);
            snapshot.capture(&values);
        })
        .after(CameraCanvasSet::Merge)
        .in_set(CameraCanvasSet::Freeze),
    )
    .unwrap();
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let mut first = None;
    for generation in 1..=3 {
        app.update().unwrap();
        let world = app.world_mut().unwrap();
        let packet = build_render_frame_packet(
            runtime.generation(),
            generation,
            Some(window.id),
            [&window],
            world.resource::<ExtractedViews>(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(packet.view_override::<u64>(id), Some(&generation));
        if generation == 2 {
            packet.finish_submission(world, false);
        } else {
            publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
        }
        assert_eq!(
            world.resource::<ViewOverrides<u64>>().get(id),
            Some(&if generation == 2 { 1 } else { generation })
        );
        first.get_or_insert(packet);
    }
    assert_eq!(first.unwrap().view_override::<u64>(id), Some(&1));
    runtime.finish().unwrap();
}
