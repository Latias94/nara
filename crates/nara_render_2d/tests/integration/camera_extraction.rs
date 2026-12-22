use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, RealTime, RuntimeControl,
    RuntimeControlRequestResult, RuntimeInstance, RuntimeTimeSettings,
};
use nara_camera_rig::CameraBrain;
use nara_core::{Mat4, Vec2};
use nara_ecs::{
    Commands, Entity, IntoScheduleConfigs, Query, ResMut, World,
    bevy_ecs::{
        entity_disabling::Disabled,
        error::BevyError,
        schedule::{LogLevel, ScheduleBuildSettings},
    },
};
use nara_render_2d::{Camera, FlatViewPlugin};
use nara_render_core::{
    ClearColor, Color, Extent2d, ExtractedView, ExtractedViews, RenderFramePacket,
    RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget, RenderViewId,
    ViewDimension, ViewLoadOp, ViewMapping2d, ViewMapping3d, ViewportRect, WorldCanvas,
    build_image_render_frame_packet, build_render_frame_packet_with_world_canvas,
    runtime_integration::RenderExtractSet, view::AdditionalViews,
};
use nara_scene::spatial::{
    ChildOf, GlobalTransform, SpatialPlugin, SpatialSet, Transform, Visibility,
};
use nara_window::{Window, WindowId, WindowPlugin, WindowResolution};

fn app(window: bool) -> App {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    if window {
        app.add_plugin(WindowPlugin::default()).unwrap();
    }
    app.add_plugins((RenderPlugin::default(), FlatViewPlugin))
        .unwrap();
    app
}

fn views(runtime: &RuntimeInstance) -> &ExtractedViews {
    runtime.world().resource::<ExtractedViews>()
}

fn edit(runtime: &mut RuntimeInstance, edit: impl FnOnce(&mut World)) {
    let outcome = runtime
        .with_driver_scope(|scope| scope.with_world_mut(edit))
        .unwrap();
    assert!(outcome.post_operation_fault.is_none());
}

fn extract(runtime: &mut RuntimeInstance) {
    runtime.drive(Duration::ZERO).unwrap();
}

fn packet(runtime: &RuntimeInstance) -> RenderFramePacket {
    let views = views(runtime);
    let time = views.captured_time().unwrap();
    build_render_frame_packet_with_world_canvas(
        runtime.generation(),
        time.real().frame,
        None,
        [&Window::default()],
        views,
        views.world_canvas(),
    )
    .unwrap()
    .unwrap()
}

#[test]
fn camera_extraction_keeps_other_dimensions_and_clears_each_target_once() {
    let mut app = app(true);
    strict_extract(&mut app);
    app.insert_resource(ClearColor(Color::WHITE)).unwrap();
    let world = app.world_mut().unwrap();
    let right = world
        .spawn((
            Camera {
                target: RenderTarget::Window(WindowId::PRIMARY),
                viewport: ViewportRect::new(640, 0, 640, 720),
                order: 4,
                ..Camera::default()
            },
            Transform::IDENTITY,
        ))
        .id();
    let left = world
        .spawn((
            Camera {
                viewport: ViewportRect::new(0, 0, 640, 720),
                ..Camera::default()
            },
            Transform::IDENTITY,
        ))
        .id();
    let camera_3d = world.spawn_empty().id();
    let view_3d = ExtractedView {
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera_3d,
        target: RenderTarget::Window(WindowId::PRIMARY),
        viewport: ViewportRect::new(0, 0, 1280, 720).unwrap(),
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        order: 2,
        load: ViewLoadOp::Load,
    };
    app.add_systems(
        CoreStage::Extract,
        (move |mut additional: ResMut<AdditionalViews>| {
            additional.capture(ViewDimension::ThreeD, |views| {
                views.push(view_3d);
                Ok::<_, BevyError>(())
            })
        })
        .in_set(RenderExtractSet::AdditionalViews)
        .in_set(RenderExtractSet::PbrViews),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    extract(&mut runtime);
    let frame = packet(&runtime);
    let [first, second, third] = frame.views() else {
        panic!("expected three views")
    };
    assert_eq!(
        (
            first.camera_entity,
            second.camera_entity,
            third.camera_entity
        ),
        (left, camera_3d, right)
    );
    assert_eq!(first.load, ViewLoadOp::Clear(Color::WHITE));
    assert_eq!(*second, view_3d);
    assert_eq!(third.load, ViewLoadOp::Load);
    assert_eq!(third.viewport.physical_x, 640);
    assert_eq!(frame.logical_target(), RenderTarget::PrimaryWindow);
    runtime.finish().unwrap();
}

#[test]
fn standalone_camera_extracts_completed_affine_projection_after_deferred_edits() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, WindowPlugin::default(), FlatViewPlugin))
        .unwrap();
    strict_extract(&mut app);
    app.add_systems(
        CoreStage::PostUpdate,
        (|mut commands: Commands| {
            let parent = commands
                .spawn(Transform {
                    translation: Vec2::new(100.0, 40.0).extend(0.0),
                    scale: Vec2::new(-2.0, 3.0).extend(1.0),
                    ..Transform::IDENTITY
                })
                .id();
            commands.spawn((
                Camera {
                    viewport: ViewportRect::new(40, 20, 320, 180),
                    projection: nara_render_data::CameraProjection::Orthographic {
                        height: 180.0,
                        zoom: 1.0,
                        near: 0.1,
                        far: 1000.0,
                    },
                    ..Camera::default()
                },
                Transform {
                    translation: Vec2::new(10.0, -5.0).extend(0.0),
                    scale: Vec2::new(0.5, 2.0).extend(1.0),
                    ..Transform::IDENTITY
                },
                ChildOf(parent),
            ));
        })
        .after(SpatialSet::PostRebaseRefresh),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    extract(&mut runtime);
    let additional = runtime.world().resource::<AdditionalViews>();
    let [view] = additional.views(ViewDimension::TwoD).unwrap() else {
        panic!("expected one view")
    };
    assert_eq!(view.load, ViewLoadOp::Load);
    assert!(
        view.mapping_2d()
            .unwrap()
            .clip_to_world(Vec2::ZERO)
            .abs_diff_eq(Vec2::new(80.0, 25.0), 1e-4)
    );
    let world_point = Vec2::new(0.0, 295.0);
    let physical = view.world_to_viewport(world_point).unwrap();
    assert!(physical.abs_diff_eq(Vec2::new(280.0, 65.0), 1e-4));
    assert!(
        view.viewport_to_world(physical)
            .unwrap()
            .abs_diff_eq(world_point, 1e-4)
    );
    runtime.finish().unwrap();
}

fn strict_extract(app: &mut App) {
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
}

#[test]
fn camera_identity_survives_visibility_and_resize_but_changes_on_reinsertion() {
    let mut app = app(true);
    let world = app.world_mut().unwrap();
    let window = world
        .query_filtered::<Entity, nara_ecs::With<Window>>()
        .single(world)
        .unwrap();
    let parent = world.spawn(Visibility::Inherited).id();
    let camera = world
        .spawn((Camera::default(), Transform::IDENTITY, ChildOf(parent)))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    extract(&mut runtime);
    let original = views(&runtime).as_slice()[0].id;

    edit(&mut runtime, |world| {
        world.entity_mut(parent).insert(Visibility::Hidden);
    });
    extract(&mut runtime);
    assert!(views(&runtime).is_empty());
    edit(&mut runtime, |world| {
        world
            .entity_mut(camera)
            .insert((Visibility::Visible, Disabled));
        world.get_mut::<Window>(window).unwrap().resolution = WindowResolution::new(960, 540);
    });
    extract(&mut runtime);
    assert!(views(&runtime).is_empty());
    edit(&mut runtime, |world| {
        world.entity_mut(camera).remove::<Disabled>();
    });
    extract(&mut runtime);
    let view = views(&runtime).as_slice()[0];
    assert_eq!(view.id, original);
    assert_eq!(view.viewport, ViewportRect::new(0, 0, 960, 540).unwrap());

    edit(&mut runtime, |world| {
        world
            .entity_mut(camera)
            .remove::<Camera>()
            .insert(Camera::default());
    });
    extract(&mut runtime);
    assert_ne!(views(&runtime).as_slice()[0].id, original);
    runtime.finish().unwrap();
}

#[test]
fn canvas_capture_uses_the_raster_that_produced_the_views() {
    let mut app = app(true);
    let canvas = WorldCanvas::new(320, 180).unwrap();
    app.insert_resource(canvas).unwrap();
    let world = app.world_mut().unwrap();
    let window = world
        .query_filtered::<Entity, nara_ecs::With<Window>>()
        .single(world)
        .unwrap();
    world.spawn((
        Camera {
            viewport: ViewportRect::new(200, 100, 200, 120),
            ..Camera::default()
        },
        Transform::IDENTITY,
    ));
    app.add_systems(
        CoreStage::Extract,
        (|mut canvas: ResMut<WorldCanvas>| {
            *canvas = WorldCanvas::new(640, 360).unwrap();
        })
        .after(RenderExtractSet::Views),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    extract(&mut runtime);
    let frame = packet(&runtime);
    assert_eq!(frame.world_canvas().unwrap().extent(), canvas.extent());
    assert_eq!(
        frame.views()[0].viewport,
        ViewportRect::new(200, 100, 120, 80).unwrap()
    );
    assert_eq!(frame.target().extent(), Extent2d::new(1280, 720).unwrap());
    assert_ne!(*runtime.world().resource::<WorldCanvas>(), canvas);

    edit(&mut runtime, |world| {
        world.get_mut::<Window>(window).unwrap().resolution = WindowResolution::new(0, 0);
    });
    extract(&mut runtime);
    assert!(views(&runtime).is_empty());
    runtime.finish().unwrap();
}

#[test]
fn captured_time_and_pose_survive_exact_step_and_image_adaptation() {
    let mut app = app(true);
    app.insert_resource(RuntimeTimeSettings::default().with_time_scale(0.5).unwrap())
        .unwrap();
    app.insert_resource(WorldCanvas::new(320, 180).unwrap())
        .unwrap();
    app.world_mut()
        .unwrap()
        .spawn((Camera::default(), Transform::IDENTITY));
    app.add_systems(
        CoreStage::FixedUpdate,
        (|mut camera: Query<&mut Transform>| {
            camera.single_mut().unwrap().translation.x += 1.0;
        })
        .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    runtime.drive(step * 5).unwrap();
    let first = packet(&runtime);
    let first_time = first.captured_time().unwrap();
    assert_eq!(first_time.real().delta, step * 5);
    assert_eq!(first_time.fixed().tick(), 2);
    assert!((first_time.render().interpolation_alpha() - 0.5).abs() < 1e-5);

    assert!(matches!(
        runtime.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    extract(&mut runtime);
    let paused = packet(&runtime);
    assert!(matches!(
        runtime.request_control(RuntimeControl::StepFixedTick),
        RuntimeControlRequestResult::Accepted(_)
    ));
    extract(&mut runtime);
    assert_eq!(packet(&runtime), paused);
    assert!(runtime.world().resource::<RealTime>().frame > paused.frame_index());

    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        paused.target().extent(),
    )
    .unwrap();
    let adapted = paused.with_image_target(image).unwrap();
    assert_eq!(adapted.target(), RenderFrameTarget::Image(image));
    assert_eq!(adapted.logical_target(), paused.logical_target());
    assert_eq!(adapted.frame_index(), paused.frame_index());
    assert_eq!(adapted.captured_time(), paused.captured_time());
    assert_eq!(adapted.world_canvas(), paused.world_canvas());
    assert_eq!(adapted.views(), paused.views());

    extract(&mut runtime);
    let next = packet(&runtime);
    assert_eq!(next.captured_time().unwrap().fixed().tick(), 3);
    for (frame, position) in [(next, 3.0), (first, 2.0)] {
        assert!(
            frame.views()[0]
                .mapping_2d()
                .unwrap()
                .clip_to_world(Vec2::ZERO)
                .abs_diff_eq(Vec2::new(position, 0.0), 1e-5)
        );
    }
    runtime.finish().unwrap();
}

#[test]
fn invalid_camera_extraction_preserves_the_previous_views_and_clock() {
    let mut app = app(true);
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((Camera::default(), Transform::IDENTITY))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    extract(&mut runtime);
    let previous = views(&runtime).clone();
    edit(&mut runtime, |world| {
        world.get_mut::<Transform>(camera).unwrap().scale = nara_core::Vec3::Z;
    });
    assert!(runtime.drive(Duration::ZERO).is_err());
    assert_eq!(views(&runtime), &previous);
    runtime.finish().unwrap();
}

#[test]
fn non_finite_camera_settings_preserve_the_previous_capture() {
    let invalid_cameras = [
        Camera {
            projection: nara_render_data::CameraProjection::Orthographic {
                height: f32::INFINITY,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            ..Camera::default()
        },
        Camera {
            clear_color: Some(Color::rgba(0.0, f32::NAN, 0.0, 1.0)),
            ..Camera::default()
        },
    ];
    for invalid in invalid_cameras {
        let mut app = app(true);
        let camera = app
            .world_mut()
            .unwrap()
            .spawn((Camera::default(), Transform::IDENTITY))
            .id();
        let mut runtime = RuntimeInstance::start(app).unwrap();
        extract(&mut runtime);
        let previous = views(&runtime).clone();
        edit(&mut runtime, |world| {
            *world.get_mut::<Camera>(camera).unwrap() = invalid;
        });
        assert!(runtime.drive(Duration::ZERO).is_err());
        assert_eq!(views(&runtime), &previous);
        runtime.finish().unwrap();
    }
}

#[test]
fn offscreen_extraction_uses_explicit_viewport_and_target() {
    let mut app = app(false);
    let image = RenderImage2d::allocate_handle().unwrap();
    let extent = Extent2d::new(320, 180).unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera {
                target: RenderTarget::Image(image),
                viewport: ViewportRect::from_extent(extent),
                clear_color: Some(Color::WHITE),
                ..Camera::default()
            },
            Transform::IDENTITY,
        ))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    extract(&mut runtime);
    let views = views(&runtime);
    let image = RenderImagePacket::new(image, extent).unwrap();
    let frame = build_image_render_frame_packet(runtime.generation().into(), 1, views, image)
        .unwrap()
        .unwrap();
    assert_eq!(frame.target(), RenderFrameTarget::Image(image));
    assert_eq!(frame.views()[0].camera_entity, camera);
    assert_eq!(frame.views()[0].load, ViewLoadOp::Clear(Color::WHITE));
    assert_eq!(frame.views()[0].viewport.extent(), extent);
    assert_eq!(frame.captured_time(), views.captured_time());
    runtime.finish().unwrap();
}

#[test]
fn zoomed_projection_round_trips_physical_pixels_and_disabled_cameras_keep_their_id() {
    let mut app = app(false);
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let viewport = ViewportRect::new(10, 20, 200, 100).unwrap();
    let camera = Camera {
        viewport: Some(viewport),
        ..Camera::default()
            .with_target(target)
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 40.0,
                zoom: 2.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap()
            .with_clear_color(Color::WHITE)
            .with_order(7)
    };
    let transform = Transform::from_xy(3.0, -5.0)
        .with_rotation_z(std::f32::consts::FRAC_PI_2)
        .with_scale(Vec2::new(-2.0, 0.5).extend(1.0));
    let entity = app.world_mut().unwrap().spawn((camera, transform)).id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    extract(&mut runtime);
    let view = views(&runtime).as_slice()[0];
    let global = runtime.world().get::<GlobalTransform>(entity).unwrap();
    let center = Vec2::new(110.0, 70.0);
    let top = Vec2::new(110.0, 20.0);
    assert_eq!(
        camera.screen_to_world(center, global, viewport),
        Some(transform.xy())
    );
    let world = camera.screen_to_world(top, global, viewport).unwrap();
    assert!(world.abs_diff_eq(Vec2::new(-2.0, -5.0), 1e-5));
    assert!(
        camera
            .world_to_screen(world, global, viewport)
            .unwrap()
            .abs_diff_eq(top, 1e-5)
    );
    assert!(
        view.viewport_to_world(top)
            .unwrap()
            .abs_diff_eq(world, 1e-5)
    );
    assert_eq!(
        (view.target, view.order, view.load),
        (target, 7, ViewLoadOp::Clear(Color::WHITE))
    );

    for zoom in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let invalid = Camera {
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 40.0,
                zoom,
                near: 0.1,
                far: 1000.0,
            },
            ..camera
        };
        assert!(invalid.screen_to_world(center, global, viewport).is_none());
    }
    edit(&mut runtime, |world| {
        *world.get_mut::<Camera>(entity).unwrap() = Camera {
            enabled: false,
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 40.0,
                zoom: f32::NAN,
                near: 0.1,
                far: 1000.0,
            },
            ..camera
        };
    });
    extract(&mut runtime);
    assert!(views(&runtime).is_empty());
    edit(&mut runtime, |world| {
        *world.get_mut::<Camera>(entity).unwrap() = camera
    });
    extract(&mut runtime);
    assert_eq!(views(&runtime).as_slice(), &[view]);
    runtime.finish().unwrap();
}

#[test]
fn normalized_layouts_follow_window_raster_and_clear_only_their_viewports() {
    use nara_render_core::NormalizedViewport;

    let mut app = app(true);
    strict_extract(&mut app);
    let world = app.world_mut().unwrap();
    let window = world
        .query_filtered::<Entity, nara_ecs::With<Window>>()
        .single(world)
        .unwrap();
    let layouts = [
        NormalizedViewport::horizontal_split(0, 2).unwrap(),
        NormalizedViewport::horizontal_split(1, 2).unwrap(),
        NormalizedViewport::vertical_split(0, 2).unwrap(),
        NormalizedViewport::vertical_split(1, 2).unwrap(),
        NormalizedViewport::quadrant(0).unwrap(),
        NormalizedViewport::quadrant(1).unwrap(),
        NormalizedViewport::quadrant(2).unwrap(),
        NormalizedViewport::quadrant(3).unwrap(),
        NormalizedViewport::new(0.75, 0.0, 0.25, 0.25).unwrap(),
    ];
    let cameras = layouts.map(|layout| {
        world
            .spawn(
                Camera::default()
                    .with_normalized_viewport(layout)
                    .with_clear_color(Color::WHITE)
                    .with_viewport_clear(true),
            )
            .id()
    });
    let manual_rect = ViewportRect::new(32, 12, 25, 40).unwrap();
    let normalized = Camera::flat_2d().with_normalized_viewport(NormalizedViewport::FULL);
    let conflicting = Camera {
        viewport: Some(manual_rect),
        ..normalized
    };
    assert!(conflicting.validate(Entity::PLACEHOLDER).is_err());
    let manual = world
        .spawn(
            normalized
                .with_viewport(manual_rect)
                .with_clear_color(Color::BLACK),
        )
        .id();
    let no_clear = world
        .spawn(Camera::default().with_order(1).with_viewport_clear(true))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let lookup = |runtime: &RuntimeInstance, entity| {
        *views(runtime)
            .as_slice()
            .iter()
            .find(|view| view.camera_entity == entity)
            .unwrap()
    };
    extract(&mut runtime);
    let ids = cameras.map(|entity| lookup(&runtime, entity).id);

    edit(&mut runtime, |world| {
        world.get_mut::<Window>(window).unwrap().resolution = WindowResolution::new(801, 603);
    });
    extract(&mut runtime);
    let rectangles = [
        (0, 0, 401, 603),
        (401, 0, 400, 603),
        (0, 0, 801, 302),
        (0, 302, 801, 301),
        (0, 0, 401, 302),
        (401, 0, 400, 302),
        (0, 302, 401, 301),
        (401, 302, 400, 301),
        (601, 0, 200, 151),
    ];
    for ((entity, id), (x, y, width, height)) in cameras.into_iter().zip(ids).zip(rectangles) {
        let view = lookup(&runtime, entity);
        assert_eq!(view.id, id);
        assert_eq!(Some(view.viewport), ViewportRect::new(x, y, width, height));
        assert_eq!(view.load, ViewLoadOp::ClearViewport(Color::WHITE));
    }
    assert_eq!(lookup(&runtime, manual).viewport, manual_rect);
    assert_eq!(
        lookup(&runtime, manual).load,
        ViewLoadOp::Clear(Color::BLACK)
    );
    assert_eq!(lookup(&runtime, no_clear).load, ViewLoadOp::Load);

    edit(&mut runtime, |world| {
        world.insert_resource(WorldCanvas::new(320, 180).unwrap())
    });
    extract(&mut runtime);
    assert_eq!(
        Some(lookup(&runtime, cameras[8]).viewport),
        ViewportRect::new(240, 0, 80, 45)
    );
    edit(&mut runtime, |world| {
        world.get_mut::<Window>(window).unwrap().resolution = WindowResolution::new(1920, 1080);
    });
    extract(&mut runtime);
    assert_eq!(
        Some(lookup(&runtime, cameras[8]).viewport),
        ViewportRect::new(240, 0, 80, 45)
    );
    runtime.finish().unwrap();
}

#[test]
fn group_framing_smooths_zoom_and_keeps_the_view_inside_camera_bounds() {
    use nara_camera_rig::{
        CameraConfiner, CameraFollow, CameraFraming, CameraRigPlugin, CameraTargetGroup,
    };

    let mut app = app(false);
    app.add_plugin(nara_input::InputPlugin).unwrap();
    app.add_plugin(CameraRigPlugin).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let world = app.world_mut().unwrap();
    let left = world.spawn(Transform::from_xy(-70.0, 0.0)).id();
    let right = world.spawn(Transform::from_xy(50.0, 0.0)).id();
    let hidden = world
        .spawn((Transform::from_xy(1000.0, 1000.0), Visibility::Hidden))
        .id();
    let camera = world
        .spawn((
            Camera {
                viewport: ViewportRect::new(0, 0, 100, 100),
                ..Camera::default()
                    .with_target(RenderTarget::Image(image))
                    .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                        height: 100.0,
                        zoom: 1.0,
                        near: 0.1,
                        far: 1000.0,
                    })
                    .unwrap()
            },
            CameraFollow::default().with_smooth_time(0.25),
            CameraFraming {
                margin: Vec2::splat(10.0),
                min_zoom: 0.5,
                max_zoom: 2.0,
                ..Default::default()
            },
            CameraConfiner::new(Vec2::splat(-100.0), Vec2::splat(100.0)),
            CameraTargetGroup(vec![left, right, hidden]),
        ))
        .id();
    let sample = |app: &App| {
        let views = app.world().resource::<ExtractedViews>();
        let mapping = views.as_slice()[0].mapping_2d().unwrap();
        let center = mapping.clip_to_world(Vec2::ZERO);
        (center, (mapping.clip_to_world(Vec2::X) - center).x)
    };
    let advance = |app: &mut App| app.update_with_delta(Duration::from_millis(250)).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(sample(&app), (Vec2::ZERO, 50.0));
    advance(&mut app);
    let (center, half) = sample(&app);
    assert!((-10.0..0.0).contains(&center.x));
    assert!((50.0..70.0).contains(&half));
    for _ in 0..16 {
        advance(&mut app);
    }
    let (center, half) = sample(&app);
    assert!(center.abs_diff_eq(Vec2::new(-10.0, 0.0), 1e-4));
    assert!((half - 70.0).abs() < 1e-4);

    let world = app.world_mut().unwrap();
    world.entity_mut(left).despawn();
    world.get_mut::<Transform>(right).unwrap().translation.x = 95.0;
    for _ in 0..16 {
        advance(&mut app);
    }
    let (center, half) = sample(&app);
    assert!(center.abs_diff_eq(Vec2::new(75.0, 0.0), 1e-4));
    assert!((half - 25.0).abs() < 1e-4);
    assert_eq!(
        app.world().get::<Transform>(camera),
        Some(&Transform::IDENTITY)
    );
    assert_eq!(
        app.world().get::<Camera>(camera).unwrap().projection,
        nara_render_data::CameraProjection::Orthographic {
            height: 100.0,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0
        }
    );
}

fn virtual_camera_fixture() -> App {
    let mut app = app(false);
    app.add_plugin(nara_input::InputPlugin).unwrap();
    app.add_plugin(nara_camera_rig::CameraRigPlugin).unwrap();
    strict_extract(&mut app);
    app
}

fn virtual_camera_image() -> Camera {
    Camera {
        viewport: ViewportRect::new(0, 0, 100, 100),
        ..Camera::default()
            .with_target(RenderTarget::Image(
                RenderImage2d::allocate_handle().unwrap(),
            ))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 100.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap()
    }
}

fn virtual_camera_view(app: &App, entity: Entity) -> ViewMapping2d {
    app.world()
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|view| view.camera_entity == entity)
        .unwrap()
        .mapping_2d()
        .unwrap()
}

#[test]
fn virtual_camera_priority_and_lens_blend_retarget_from_the_last_displayed_shot() {
    use nara_animation::Easing;
    use nara_camera_rig::VirtualCamera;

    let mut app = virtual_camera_fixture();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            virtual_camera_image(),
            CameraBrain::default().with_default_blend(0.5, Easing::Linear),
        ))
        .id();
    let other = world
        .spawn((virtual_camera_image(), CameraBrain::new(9)))
        .id();
    let tied = [0.0, 4.0].map(|x| {
        world
            .spawn((VirtualCamera::default(), Transform::from_xy(x, 0.0)))
            .id()
    });
    let other_shot = world
        .spawn((
            VirtualCamera {
                channel: 9,
                ..Default::default()
            },
            Transform::from_xy(256.0, 0.0),
        ))
        .id();
    let hidden = world.spawn((Transform::IDENTITY, Visibility::Hidden)).id();
    world.spawn((
        VirtualCamera {
            priority: i32::MAX,
            ..Default::default()
        },
        ChildOf(hidden),
    ));
    world.spawn(VirtualCamera {
        priority: i32::MAX,
        enabled: false,
        ..Default::default()
    });
    let advance = |app: &mut App, millis| {
        app.update_with_delta(Duration::from_millis(millis))
            .unwrap()
    };
    let active = |app: &App, entity| app.world().get::<CameraBrain>(entity).unwrap().active();
    let progress = |app: &App| {
        app.world()
            .get::<CameraBrain>(camera)
            .unwrap()
            .blend_progress()
    };
    advance(&mut app, 0);
    let winner = tied
        .into_iter()
        .min_by_key(|entity| entity.to_bits())
        .unwrap();
    assert_eq!(active(&app, camera), Some(winner));
    assert_eq!(active(&app, other), Some(other_shot));
    assert_eq!(app.world().resource::<ExtractedViews>().as_slice().len(), 2);
    let original = virtual_camera_view(&app, camera);
    let origin = original.clip_to_world(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    let first = world
        .spawn((
            VirtualCamera {
                priority: 2,
                height: Some(200.0),
                zoom: Some(3.0),
                ..Default::default()
            },
            Transform::from_xy(40.0, 0.0),
        ))
        .id();
    for shot in tied {
        world.entity_mut(shot).despawn();
    }
    advance(&mut app, 125);
    assert_eq!(virtual_camera_view(&app, camera), original);
    assert_eq!(progress(&app), 0.0);
    advance(&mut app, 250);
    assert_eq!(progress(&app), 0.5);
    let midpoint = virtual_camera_view(&app, camera);
    let mid = origin.lerp(Vec2::X * 40.0, 0.5);
    assert!(midpoint.clip_to_world(Vec2::ZERO).abs_diff_eq(mid, 1e-5));
    assert!(
        midpoint
            .clip_to_world(Vec2::Y)
            .abs_diff_eq(mid + Vec2::Y * 37.5, 1e-5)
    );
    let world = app.world_mut().unwrap();
    let next = world
        .spawn((
            VirtualCamera {
                priority: 1,
                height: Some(250.0),
                zoom: Some(4.0),
                blend_duration: 0.5,
                blend_easing: Easing::QuadIn,
                ..Default::default()
            },
            Transform::from_xy(80.0, 0.0),
        ))
        .id();
    world.get_mut::<VirtualCamera>(first).unwrap().enabled = false;
    advance(&mut app, 125);
    assert_eq!(active(&app, camera), Some(next));
    assert_eq!(virtual_camera_view(&app, camera), midpoint);
    advance(&mut app, 250);
    let eased = virtual_camera_view(&app, camera);
    let eased_center = mid.lerp(Vec2::X * 80.0, 0.25);
    assert!(
        eased
            .clip_to_world(Vec2::ZERO)
            .abs_diff_eq(eased_center, 1e-5)
    );
    assert!(
        eased
            .clip_to_world(Vec2::Y)
            .abs_diff_eq(eased_center + Vec2::Y * 35.0, 1e-5)
    );
    app.world_mut().unwrap().entity_mut(next).despawn();
    advance(&mut app, 125);
    assert_eq!(active(&app, camera), None);
    assert_eq!(virtual_camera_view(&app, camera), eased);
    advance(&mut app, 250);
    advance(&mut app, 250);
    assert!(
        virtual_camera_view(&app, camera)
            .clip_to_world(Vec2::ZERO)
            .abs_diff_eq(Vec2::ZERO, 1e-5)
    );
    assert_eq!(
        app.world().get::<Transform>(camera),
        Some(&Transform::IDENTITY)
    );
    assert_eq!(
        app.world().get::<Camera>(camera).unwrap().projection,
        nara_render_data::CameraProjection::Orthographic {
            height: 100.0,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0
        }
    );
}

#[test]
fn timeline_markers_cut_by_name_and_blend_to_a_bound_entity() {
    use nara_animation::AnimationPlugin;
    use nara_animation::timeline::{
        CameraCutMarker, TimelineAsset, TimelineBindings, TimelinePlayer, TimelinePlugin,
        TimelineTarget, TimelineTrack,
    };
    use nara_asset::{AssetPlugin, add_asset};
    use nara_camera_rig::VirtualCamera;
    use nara_scene::Name;

    let mut app = virtual_camera_fixture();
    app.add_plugins((AssetPlugin, AnimationPlugin, TimelinePlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((virtual_camera_image(), CameraBrain::default()))
        .id();
    let high = world
        .spawn((
            VirtualCamera {
                priority: 2,
                ..Default::default()
            },
            Transform::from_xy(2.0, 0.0),
        ))
        .id();
    let cut = world
        .spawn((
            VirtualCamera::default(),
            Transform::from_xy(10.0, 0.0),
            Name::new("cut"),
        ))
        .id();
    let blend = world
        .spawn((VirtualCamera::default(), Transform::from_xy(30.0, 0.0)))
        .id();
    let timeline = add_asset(
        world,
        TimelineAsset::new(
            2.0,
            vec![TimelineTrack::CameraCut {
                markers: vec![
                    CameraCutMarker {
                        time_secs: 0.125,
                        camera: TimelineTarget::Named("cut".into()),
                        blend_secs: 0.0,
                    },
                    CameraCutMarker {
                        time_secs: 0.25,
                        camera: TimelineTarget::Named("bound".into()),
                        blend_secs: 0.5,
                    },
                ],
            }],
        )
        .unwrap(),
    )
    .unwrap();
    world.spawn((
        TimelinePlayer::new(timeline),
        TimelineBindings {
            named: [("bound".into(), blend)].into(),
            ..Default::default()
        },
    ));
    let advance = |app: &mut App, millis| {
        app.update_with_delta(Duration::from_millis(millis))
            .unwrap()
    };
    let active = |app: &App| app.world().get::<CameraBrain>(camera).unwrap().active();
    let center = |app: &App| virtual_camera_view(app, camera).clip_to_world(Vec2::ZERO).x;
    advance(&mut app, 0);
    assert_eq!(active(&app), Some(high));
    advance(&mut app, 125);
    assert_eq!(active(&app), Some(cut));
    assert!((center(&app) - 10.0).abs() < 1e-5);
    advance(&mut app, 125);
    assert_eq!(active(&app), Some(blend));
    assert!((center(&app) - 10.0).abs() < 1e-5);
    advance(&mut app, 250);
    assert!((center(&app) - 20.0).abs() < 1e-5);
    advance(&mut app, 250);
    assert!((center(&app) - 30.0).abs() < 1e-5);
    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera>(blend)
        .unwrap()
        .enabled = false;
    advance(&mut app, 125);
    assert_eq!(active(&app), Some(high));
    assert!((center(&app) - 30.0).abs() < 1e-5);
    advance(&mut app, 250);
    assert!((center(&app) - 2.0).abs() < 1e-5);
}

#[test]
fn extreme_valid_v1_framing_zoom_preserves_validated_camera_shot() {
    use nara_camera_rig::{CameraFollow, CameraFraming, CameraRigPlugin, CameraTargetGroup};

    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        nara_input::InputPlugin,
        CameraRigPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Window {
        resolution: WindowResolution::new(320, 180),
        ..Window::default()
    });
    let target = world
        .spawn(Transform::from_translation(Vec2::new(4.0, 2.0).extend(0.0)))
        .id();
    let camera = world
        .spawn((
            Camera {
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 100.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                },
                ..Default::default()
            },
            Transform::default(),
            CameraFollow::default(),
            CameraFraming {
                min_zoom: f32::MIN_POSITIVE,
                max_zoom: f32::MIN_POSITIVE,
                ..Default::default()
            },
            CameraTargetGroup(vec![target]),
        ))
        .id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let extracted = app.world().resource::<ExtractedViews>();
    assert_eq!(extracted.len(), 1);
    assert_eq!(extracted.as_slice()[0].camera_entity, camera);
}
