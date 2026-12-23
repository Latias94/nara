use nara_app::{App, CoreStage};
use nara_core::Vec3;
use nara_core::{Color, Mat4, Vec2};
use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
use nara_ecs::{IntoScheduleConfigs, Query};
use nara_render_core::{Extent2d, RenderImage2d, RenderImagePacket, ViewLoadOp};
use nara_render_core::{
    ExtractedView, NormalizedViewport, RenderImageTargets, RenderTarget, ViewDimension,
    ViewportRect, WorldCanvas, view::AdditionalViews,
};
use nara_scene::spatial::{ChildOf, SpatialPlugin, SpatialSet, Transform, Visibility};
use nara_window::{PrimaryWindowId, Window};
use nara_window::{WindowId, WindowResolution};
use std::f32::consts::PI;

use super::*;

#[test]
fn camera_builders_chain_and_preserve_other_settings() {
    let viewport = ViewportRect::new(8, 12, 64, 48);
    let original = Camera {
        pipeline: nara_render_data::CameraPipeline::Pbr3d(nara_render_data::Pbr3dCameraConfig {
            msaa: MsaaSamples::X4,
            ..Default::default()
        }),

        viewport,
        ..Camera::pbr_3d()
    };
    assert_eq!(original.pbr().unwrap().exposure, 0.0);

    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 5.0,
        near: 0.1,
        far: 10.0,
    };
    let target = RenderTarget::Window(WindowId::new(25));
    let mut camera = original
        .try_with_projection(projection)
        .unwrap()
        .with_clear_color(Color::BLACK)
        .with_order(3)
        .with_target(target)
        .with_enabled(false);
    camera.pbr_mut().unwrap().exposure = -2.0;
    assert_eq!(
        camera,
        Camera {
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    exposure: -2.0,
                    ..*original.pbr().unwrap()
                }
            ),
            projection,
            clear_color: Some(Color::BLACK),
            order: 3,
            target,
            enabled: false,

            ..original
        }
    );
    assert_eq!(camera.with_clear_color(None).clear_color, None);
}

#[test]
fn reverse_z_depth_and_offset_viewport_rays_agree() {
    let viewport = ViewportRect::new(11, 29, 200, 100).unwrap();
    let camera_to_world = Mat4::from_translation(Vec3::new(3.0, 4.0, 5.0));
    let projections = [
        CameraProjection::Perspective {
            fov_y: PI * 0.5,
            near: 0.5,
            far: Some(64.0),
        },
        CameraProjection::Perspective {
            fov_y: PI * 0.5,
            near: 0.5,
            far: None,
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 6.0,
            near: 0.5,
            far: 64.0,
        },
    ];
    let translation = camera_to_world.w_axis.truncate();
    let center = Vec2::new(111.0, 79.0);
    for projection in projections {
        let camera = Camera {
            projection,
            ..Camera::pbr_3d()
        };
        let mapping = projection.view_mapping(camera_to_world, viewport).unwrap();
        let near = translation + Vec3::NEG_Z * projection.near();
        let far = translation + Vec3::NEG_Z * projection.far().unwrap_or(1_000_000.0);
        assert!(mapping.project(near).unwrap().abs_diff_eq(Vec3::Z, 1e-5));
        assert!(mapping.project(far).unwrap().abs_diff_eq(Vec3::ZERO, 1e-5));
        let ray = camera
            .viewport_to_ray(camera_to_world, viewport, center)
            .unwrap();
        assert!(ray.origin().abs_diff_eq(near, 1e-5));
        assert!(ray.direction().abs_diff_eq(Vec3::NEG_Z, 1e-5));

        let ray = camera
            .viewport_to_ray(camera_to_world, viewport, Vec2::new(211.0, 29.0))
            .unwrap();
        let near_offset = match projection {
            CameraProjection::Perspective { .. } => Vec2::new(1.0, 0.5),
            CameraProjection::Orthographic { .. } => Vec2::new(6.0, 3.0),
        };
        assert!(
            ray.origin()
                .abs_diff_eq(near + near_offset.extend(0.0), 1e-5)
        );
        if matches!(projection, CameraProjection::Orthographic { .. }) {
            assert!(ray.direction().abs_diff_eq(Vec3::NEG_Z, 1e-5));
        } else {
            assert!(
                ray.direction()
                    .abs_diff_eq(Vec3::new(2.0, 1.0, -1.0).normalize(), 1e-5)
            );
        }
    }
}

#[test]
fn invalid_clip_distances_viewport_and_pose_are_rejected() {
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    for projection in [
        CameraProjection::Perspective {
            fov_y: PI,
            near: 1.0,
            far: None,
        },
        CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.0,
            far: None,
        },
        CameraProjection::Perspective {
            fov_y: 1.0,
            near: 1.0,
            far: Some(f32::INFINITY),
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 0.0,
            near: 0.0,
            far: 4.0,
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 5.0,
            near: 2.0,
            far: 1.0,
        },
    ] {
        assert!(projection.projection_matrix(viewport).is_none());
    }
    assert!(
        CameraProjection::default()
            .view_mapping(Mat4::ZERO, viewport)
            .is_none()
    );
    let empty = ViewportRect {
        physical_height: 0,
        ..viewport
    };
    assert!(
        CameraProjection::default()
            .projection_matrix(empty)
            .is_none()
    );
}

#[test]
fn window_camera_uses_completed_visibility_and_keeps_its_id_across_changes() {
    let mut app = fixture();
    let window_id = WindowId::new(25);
    app.insert_resource(PrimaryWindowId(window_id)).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Window::new("Fixture", WindowResolution::new(100, 80)).with_id(window_id));
    let parent = world.spawn(Transform::default()).id();
    let camera = Camera {
        viewport: ViewportRect::new(80, 68, 40, 40),
        ..Camera::pbr_3d()
    };
    let entity = world.spawn((camera, ChildOf(parent))).id();
    app.add_systems(
        CoreStage::PostUpdate,
        (move |mut transforms: Query<&mut Transform>| {
            transforms.get_mut(parent).unwrap().translation = Vec3::X * 3.0;
        })
        .after(SpatialSet::PostRebaseRefresh),
    )
    .unwrap();

    app.update().unwrap();
    let [first] = views(&app) else {
        panic!("expected one camera view")
    };
    let id = first.id;
    assert_eq!(first.camera_entity, entity);
    assert_eq!(first.viewport, ViewportRect::new(80, 68, 20, 12).unwrap());
    assert_eq!(first.load, ViewLoadOp::Load);
    let ray = first.viewport_to_ray(Vec2::new(90.0, 74.0)).unwrap();
    assert!(ray.origin().abs_diff_eq(Vec3::new(3.0, 0.0, -0.1), 1e-5));

    app.world_mut()
        .unwrap()
        .entity_mut(parent)
        .insert(Visibility::Hidden);
    app.update().unwrap();
    assert!(views(&app).is_empty());

    let world = app.world_mut().unwrap();
    world.entity_mut(parent).insert(Visibility::Inherited);
    world.entity_mut(entity).insert(Camera {
        target: RenderTarget::Window(window_id),
        clear_color: Some(Color::WHITE),
        order: 5,
        ..camera
    });
    app.update().unwrap();
    let [next] = views(&app) else {
        panic!("expected one camera view")
    };
    assert_eq!(next.id, id);
    assert_eq!(next.order, 5);
    assert_eq!(next.load, ViewLoadOp::Clear(Color::WHITE));

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Camera>()
        .insert(camera);
    app.update().unwrap();
    assert_ne!(views(&app)[0].id, id);
}

#[test]
fn offscreen_camera_uses_registered_extent_and_accepts_manual_viewport_fallback() {
    let mut app = fixture();
    let image = RenderImage2d::allocate_handle().unwrap();
    let camera = Camera {
        target: RenderTarget::Image(image),
        viewport: ViewportRect::new(10, 12, 64, 48),
        ..Camera::pbr_3d()
    };
    let entity = app.world_mut().unwrap().spawn(camera).id();
    app.update().unwrap();
    let [manual] = views(&app) else {
        panic!("expected one image view")
    };
    let id = manual.id;
    assert_eq!(manual.target, camera.target);
    assert_eq!(Some(manual.viewport), camera.viewport);

    let extent = Extent2d::new(60, 50).unwrap();
    let mut targets = RenderImageTargets::default();
    targets.insert(RenderImagePacket::new(image, extent).unwrap());
    app.insert_resource(targets).unwrap();
    app.update().unwrap();
    assert_eq!(views(&app)[0].id, id);
    assert_eq!(
        views(&app)[0].viewport,
        ViewportRect::new(10, 12, 50, 38).unwrap()
    );

    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(entity)
        .unwrap()
        .viewport = None;
    app.update().unwrap();
    assert_eq!(
        views(&app)[0].viewport,
        ViewportRect::from_extent(extent).unwrap()
    );
}

fn fixture() -> App {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    install_pbr_view_extraction(&mut app).unwrap();
    app
}

#[test]
fn publish_views_reads_the_current_merged_camera() {
    use nara_render_core::{ExtractedViews, RenderPlugin};

    let mut app = fixture();
    app.add_plugin(RenderPlugin::default()).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut targets = RenderImageTargets::default();
    targets.insert(RenderImagePacket::new(image, Extent2d::new(64, 48).unwrap()).unwrap());
    app.insert_resource(targets).unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d().with_target(RenderTarget::Image(image)),
            Transform::from_xyz(3.0, 0.0, 0.0),
        ))
        .id();
    app.add_systems(
        CoreStage::Extract,
        (move |views: Res<ExtractedViews>| {
            let [view] = views.as_slice() else {
                panic!("expected the current merged view");
            };
            assert_eq!(view.camera_entity, camera);
            assert_eq!(
                view.mapping_3d().unwrap().camera_world_position(),
                Some(Vec3::X * 3.0)
            );
        })
        .in_set(SpatialExtractSet::PublishViews)
        .before(nara_render_data::AtmosphereSet::Pbr),
    )
    .unwrap();
    app.update().unwrap();
}

fn views(app: &App) -> &[ExtractedView] {
    app.world()
        .resource::<AdditionalViews>()
        .views(ViewDimension::ThreeD)
        .unwrap()
}

#[test]
fn normalized_layouts_track_window_resize_and_keep_x4_clears_local() {
    let mut app = fixture();
    app.insert_resource(PrimaryWindowId(WindowId::PRIMARY))
        .unwrap();
    let world = app.world_mut().unwrap();
    let window = world
        .spawn(Window::new("Split", WindowResolution::new(640, 480)))
        .id();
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
            .spawn(Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::X4,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
                    .with_normalized_viewport(layout)
                    .with_clear_color(Color::WHITE)
                    .with_viewport_clear(true)
            })
            .id()
    });
    let view = |app: &App, entity| {
        *views(app)
            .iter()
            .find(|view| view.camera_entity == entity)
            .unwrap()
    };
    app.update().unwrap();
    assert_eq!(
        Some(view(&app, cameras[8]).viewport),
        ViewportRect::new(480, 0, 160, 120)
    );
    let ids = cameras.map(|entity| view(&app, entity).id);
    app.world_mut()
        .unwrap()
        .get_mut::<Window>(window)
        .unwrap()
        .resolution = WindowResolution::new(801, 603);
    app.update().unwrap();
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
        let captured = view(&app, entity);
        assert_eq!(captured.id, id);
        assert_eq!(
            Some(captured.viewport),
            ViewportRect::new(x, y, width, height)
        );
        assert_eq!(captured.load, ViewLoadOp::ClearViewport(Color::WHITE));
    }
    let manual = ViewportRect::new(10, 5, 80, 60).unwrap();
    let mut camera = app
        .world_mut()
        .unwrap()
        .get_mut::<Camera>(cameras[0])
        .unwrap();
    let mut invalid = *camera;
    invalid.viewport = Some(manual);
    assert!(invalid.validate(cameras[0]).is_err());
    *camera = camera.with_viewport(manual);
    app.insert_resource(WorldCanvas::new(320, 180).unwrap())
        .unwrap();
    app.update().unwrap();
    assert_eq!(view(&app, cameras[0]).viewport, manual);
    assert_eq!(
        Some(view(&app, cameras[8]).viewport),
        ViewportRect::new(240, 0, 80, 45)
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Window>(window)
        .unwrap()
        .resolution = WindowResolution::new(1920, 1080);
    app.update().unwrap();
    assert_eq!(
        Some(view(&app, cameras[8]).viewport),
        ViewportRect::new(240, 0, 80, 45)
    );
}

#[test]
fn normalized_image_viewport_waits_for_and_tracks_registered_extent() {
    let mut app = fixture();
    let image = RenderImage2d::allocate_handle().unwrap();
    app.world_mut().unwrap().spawn(
        Camera::pbr_3d()
            .with_target(RenderTarget::Image(image))
            .with_normalized_viewport(NormalizedViewport::quadrant(3).unwrap())
            .with_viewport_clear(true),
    );
    app.update().unwrap();
    assert!(views(&app).is_empty());
    let mut targets = RenderImageTargets::default();
    targets.insert(RenderImagePacket::new(image, Extent2d::new(101, 81).unwrap()).unwrap());
    app.insert_resource(targets).unwrap();
    app.update().unwrap();
    assert_eq!(
        Some(views(&app)[0].viewport),
        ViewportRect::new(51, 41, 50, 40)
    );
    assert_eq!(views(&app)[0].load, ViewLoadOp::Load);
    app.world_mut()
        .unwrap()
        .resource_mut::<RenderImageTargets>()
        .insert(RenderImagePacket::new(image, Extent2d::new(64, 48).unwrap()).unwrap());
    app.update().unwrap();
    assert_eq!(
        Some(views(&app)[0].viewport),
        ViewportRect::new(32, 24, 32, 24)
    );
}

#[test]
fn shot_overrides_clear_before_prepare_even_when_extract_views_was_skipped() {
    use nara_ecs::{Res, ResMut, Resource};

    #[derive(Resource)]
    struct Gate {
        run_producer: bool,
        run_extract: bool,
    }

    let mut app = fixture();
    let window_id = WindowId::new(77);
    app.insert_resource(PrimaryWindowId(window_id)).unwrap();
    app.insert_resource(Gate {
        run_producer: true,
        run_extract: false,
    })
    .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Window::new("Gate", WindowResolution::new(100, 100)).with_id(window_id));
    let camera = world.spawn((Camera::pbr_3d(), Transform::IDENTITY)).id();

    app.configure_sets(
        CoreStage::Extract,
        PbrViewSet::ExtractViews.run_if(|gate: Res<Gate>| gate.run_extract),
    )
    .unwrap();
    app.add_systems(
        CoreStage::Extract,
        (move |mut overrides: ResMut<CameraShotOverrides>| {
            overrides.insert(
                camera,
                ShotOverride::Pbr {
                    world_from_camera: Mat4::from_translation(Vec3::new(9.0, 0.0, 0.0)),
                    projection: CameraProjection::default(),
                    local_offset: None,
                },
            );
        })
        .in_set(PbrViewSet::PrepareOverrides)
        .run_if(|gate: Res<Gate>| gate.run_producer),
    )
    .unwrap();

    // Frame 1: producer writes override, ExtractViews is skipped.
    app.update().unwrap();
    assert!(views(&app).is_empty());

    // Frame 2: producer is skipped, ExtractViews runs and must NOT see Frame 1's stale override.
    let mut gate = app.world_mut().unwrap().resource_mut::<Gate>();
    gate.run_producer = false;
    gate.run_extract = true;
    app.update().unwrap();
    let [extracted] = views(&app) else {
        panic!("expected one camera view on frame 2");
    };
    let ray = extracted.viewport_to_ray(Vec2::new(50.0, 50.0)).unwrap();
    assert!(
        ray.origin().x.abs() < 1e-4,
        "expected un-overridden camera at x=0, got {:?}",
        ray.origin()
    );
}

#[test]
fn pbr_dispatch_freezes_layers_and_ignores_flat_or_disabled_entities() {
    use nara_render_data::RenderLayers;
    let mut app = fixture();
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let rect = ViewportRect::new(0, 0, 64, 64).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<CameraPipelines>()
        .register(CameraKind::Flat2d);
    world.spawn(Camera::flat_2d().with_target(target).with_viewport(rect));
    let camera = Camera::pbr_3d()
        .with_target(target)
        .with_viewport(rect)
        .with_render_layers(RenderLayers::layer(3));
    world.spawn((camera, Disabled));
    world.spawn(camera.with_enabled(false));
    let entity = world.spawn((camera, RenderLayers::ALL)).id();
    app.update().unwrap();
    let [view] = views(&app) else {
        panic!("expected only the active PBR camera")
    };
    let frozen = *view;
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(entity).unwrap().render_layers = RenderLayers::NONE;
    assert_eq!(
        crate::visibility::ViewVisibility::capture(world, &frozen).layers(),
        RenderLayers::layer(3)
    );
    app.update().unwrap();
    assert_eq!(views(&app)[0].id, frozen.id);
    assert_eq!(views(&app)[0].view_layers, RenderLayers::NONE.mask());
}

#[test]
fn pose_and_projection_follow_the_first_valid_mapping() {
    let camera = Camera::pbr_3d();
    let fallback = Mat4::from_translation(Vec3::Z);
    let directed = Mat4::from_translation(Vec3::Y);
    let shift = Mat4::from_translation(Vec3::X);
    let ortho = CameraProjection::Orthographic {
        height: 10.,
        zoom: 2.,
        near: 0.,
        far: 50.,
    };
    let viewport = ViewportRect::new(0, 0, 64, 48).unwrap();
    for (pose, offset, expected, projection, eye) in [
        (directed, shift, directed * shift, ortho, directed),
        (directed, Mat4::ZERO, directed, ortho, directed),
        (
            Mat4::ZERO,
            shift,
            fallback * shift,
            camera.projection,
            fallback,
        ),
        (
            Mat4::ZERO,
            Mat4::ZERO,
            fallback,
            camera.projection,
            fallback,
        ),
    ] {
        let shot = ShotOverride::Pbr {
            world_from_camera: pose,
            projection: ortho,
            local_offset: Some(offset),
        };
        let (mapping, actual) = resolve_shot(&camera, fallback, viewport, Some(&shot)).unwrap();
        assert_eq!(actual.projection, projection);
        assert_eq!(actual.world_from_camera, expected);
        assert_eq!(actual.unshaken, eye);
        assert_eq!(
            mapping,
            projection.view_mapping(expected, viewport).unwrap()
        );
    }
}

#[test]
fn missing_global_transform_fails_camera_capture() {
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    let mut app = fixture();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(Camera::pbr_3d().with_viewport(ViewportRect::new(0, 0, 64, 32).unwrap()))
        .id();
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    let dimension = nara_render_core::ViewDimension::ThreeD;
    assert_eq!(
        world
            .resource::<super::AdditionalViews>()
            .views(dimension)
            .unwrap()
            .len(),
        1
    );
    world.entity_mut(entity).remove::<super::GlobalTransform>();
    let error = world
        .run_system_once::<_, (), _>(super::extract_views)
        .unwrap_err();
    assert!(
        error.to_string().contains("has no GlobalTransform"),
        "{error}"
    );
    assert!(
        world
            .resource::<super::AdditionalViews>()
            .views(dimension)
            .is_none()
    );
}
