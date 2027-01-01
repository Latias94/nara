use crate::*;
use nara_app::App;
use nara_app::VirtualTime;
use nara_core::{Affine2, Affine3A, Quat, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_data::{ViewVolumeWeights, VolumeObserver};
use nara_render_frame::RenderViewId;
use nara_scene::EntityOrderKey;
#[cfg(any(feature = "3d", not(feature = "2d")))]
use nara_scene::{
    FloatingOrigin3d,
    spatial::{ChildOf, GlobalTransform, OriginExempt, Transform},
};
use std::time::Duration;
fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        nara_input::InputPlugin,
        nara_scene::spatial::SpatialPlugin,
        nara_render_frame::RenderPlugin::default(),
        #[cfg(feature = "2d")]
        nara_render_2d::FlatViewPlugin,
        CameraRigPlugin,
    ))
    .unwrap();
    app
}

#[cfg(feature = "2d")]
#[test]
fn flat_prepare_reuses_convex_planes_with_shake_and_refreshes_changed_inputs() {
    use nara_ecs::{DetectChanges, DetectChangesMut};
    use nara_render_frame::ExtractedViews;
    use nara_scene::{WorldOriginOffset3d, spatial::Transform};
    use nara_window::{PrimaryWindowId, Window, WindowResolution};

    let bounds = |right| CameraConfiner {
        bounds: CameraBounds::Convex {
            vertices: vec![
                Vec2::new(-100., -100.),
                Vec2::new(right, -100.),
                Vec2::new(right, 100.),
                Vec2::new(-100., 100.),
            ],
        },
    };
    let mut app = app();
    let world = app.world_mut().unwrap();
    let window = Window::new("Confiner", WindowResolution::new(100, 100));
    world.insert_resource(PrimaryWindowId(window.id));
    let window = world.spawn(window).id();
    let camera = world
        .spawn((
            Camera {
                projection: CameraProjection::Orthographic {
                    height: 20.,
                    zoom: 1.,
                    near: 0.1,
                    far: 1000.,
                },
                ..Default::default()
            },
            bounds(20.),
            Transform::from_xyz(75., 0., 0.),
            CameraShake {
                initial_trauma: 1.,
                decay: 0.,
                max_translation: Vec3::ZERO,
                max_rotation: Vec3::Z * 0.4,
                ..CameraShake::flat_2d()
            },
        ))
        .id();
    let check = |app: &App, width, right: f32| {
        let views = app.world().resource::<ExtractedViews>();
        let view = views
            .as_slice()
            .iter()
            .find(|view| view.camera_entity == camera)
            .unwrap();
        assert_eq!(view.viewport.physical_width, width);
        let mapping = view.mapping_2d().unwrap();
        let x = [
            Vec2::ONE,
            Vec2::NEG_ONE,
            Vec2::new(-1., 1.),
            Vec2::new(1., -1.),
        ]
        .map(|clip| mapping.clip_to_world(clip).x)
        .into_iter()
        .fold(f32::NEG_INFINITY, f32::max);
        assert!(
            (x - right).abs() < 1e-4,
            "right edge {x} instead of {right}"
        );
        assert!(mapping.camera().0.x_axis.y.abs() > 1e-4);
        mapping.clip_to_world(Vec2::ZERO).x
    };
    app.update_with_delta(Duration::from_millis(37)).unwrap();
    let initial = check(&app, 100, 20.);
    {
        let mut confiner = app
            .world_mut()
            .unwrap()
            .get_mut::<CameraConfiner>(camera)
            .unwrap();
        let tick = confiner.last_changed();
        *confiner = bounds(15.);
        confiner.set_last_changed(tick);
    }
    app.update_display_boundary(false).unwrap();
    let narrowed = check(&app, 100, 15.);
    assert!(narrowed < initial - 4.);
    app.world_mut()
        .unwrap()
        .get_mut::<Window>(window)
        .unwrap()
        .resolution = WindowResolution::new(200, 100);
    app.update_display_boundary(false).unwrap();
    let wide = check(&app, 200, 15.);
    assert!(wide < narrowed - 8.);
    app.world_mut()
        .unwrap()
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset[0] = 5.;
    app.update_display_boundary(false).unwrap();
    assert!((check(&app, 200, 10.) - wide + 5.).abs() < 1e-4);
}

#[cfg(all(feature = "2d", feature = "3d"))]
#[test]
fn first_frame_pixel_canvas_is_shared_by_flat_and_fullscreen_pbr() {
    use nara_app::{CoreStage, RuntimeInstance};
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
    use nara_render_frame::{
        CanvasCandidate, ExtractedViews, PixelArtPreset2d, ViewportRect, WorldCanvas,
        build_render_frame_packet, runtime_integration::publish_presented_world_frame,
    };
    use nara_window::{PrimaryWindowId, Window, WindowResolution};

    let mut app = app();
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let window = Window::new("Mixed", WindowResolution::new(800, 600));
    world.insert_resource(PrimaryWindowId(window.id));
    let window = world.spawn(window).id();
    let pbr = world.spawn(Camera::pbr_3d()).id();
    let preset = PixelArtPreset2d::new(nara_core::UVec2::new(320, 180));
    let flat = world.spawn(Camera::pixel_art(preset).unwrap()).id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let world = runtime.world();
    assert!(!world.contains_resource::<WorldCanvas>());
    let window = world.get::<Window>(window).unwrap();
    let packet = build_render_frame_packet(
        runtime.generation(),
        1,
        Some(window.id),
        [window],
        world.resource::<ExtractedViews>(),
    )
    .unwrap()
    .unwrap();
    let viewport = ViewportRect::new(0, 0, 320, 180).unwrap();
    assert_eq!(packet.world_canvas().unwrap().extent(), viewport.extent());
    assert_eq!(packet.views().len(), 2);
    for (eye, is_pbr) in [(flat, false), (pbr, true)] {
        let view = packet
            .views()
            .iter()
            .find(|v| v.camera_entity == eye)
            .unwrap();
        assert_eq!(view.viewport, viewport);
        assert_eq!(view.mapping_3d().is_some(), is_pbr);
    }

    // The last published raster must not survive withdrawal of the preset.
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                publish_presented_world_frame(world, &packet, None);
                assert!(world.contains_resource::<WorldCanvas>());
                *world.get_mut::<Camera>(flat).unwrap() = Camera::flat_2d();
            })
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let previous = runtime.world().resource::<ExtractedViews>().clone();
    assert_eq!(previous.world_canvas(), None);
    assert_eq!(previous.len(), 2);
    for view in previous.as_slice() {
        assert_eq!(Some(view.viewport), ViewportRect::new(0, 0, 800, 600));
    }

    // Incompatible declarations must leave both dimensions at the same generation.
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                *world.get_mut::<Camera>(flat).unwrap() = Camera::pixel_art(preset).unwrap();
                world.spawn(
                    Camera::pixel_art(PixelArtPreset2d::new(nara_core::UVec2::new(160, 90)))
                        .unwrap(),
                );
            })
        })
        .unwrap();
    assert!(runtime.drive(Duration::ZERO).is_err());
    assert!(runtime.world().resource::<CanvasCandidate>().failed());
    assert_eq!(runtime.world().resource::<ExtractedViews>(), &previous);
    runtime.finish().unwrap();
}

#[test]
#[cfg(any(feature = "3d", not(feature = "2d")))]
fn mixed_channels_keep_pbr_and_missing_camera_is_reported() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let missing = world.spawn(CameraBrain::default()).id();
    let camera = world.spawn((Camera::pbr_3d(), CameraBrain::default())).id();
    world.spawn(VirtualCamera {
        priority: i32::MAX,
        ..Default::default()
    });
    let active = world
        .spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(5., 0., 0.)))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(world.get::<Camera>(missing).is_none());
    assert!(
        world
            .resource::<RigDiagnostics>()
            .0
            .contains(&(missing, RigIssue::MissingPhysicalCamera))
    );
    assert!(world.get::<Camera>(camera).unwrap().pbr().is_some());
    assert_eq!(
        world.get::<CameraBrain>(camera).unwrap().active(),
        Some(active)
    );
    assert_eq!(
        world
            .resource::<CameraPresentationPoses>()
            .get(camera)
            .unwrap()
            .translation
            .x,
        5.
    );
    assert!(
        VirtualCamera {
            projection: Some(CameraProjection::default()),
            ..Default::default()
        }
        .validate_schema()
        .is_err()
    );
    assert!(
        VirtualCamera {
            zoom: Some(1.),
            ..VirtualCamera::pbr_3d()
        }
        .validate_schema()
        .is_err()
    );
}
fn volume(entity: Entity) -> VolumeCandidate {
    VolumeCandidate {
        entity,
        exempt: false,
        order: EntityOrderKey::Runtime(entity),
        pose: Affine3A::IDENTITY,
        volume: AtmosphereVolume {
            blend_distance: 2.,
            ..Default::default()
        },
    }
}
#[test]
fn volume_surface_corner_smoothstep_and_domain() {
    let mut c = volume(Entity::PLACEHOLDER);
    let mut out = Vec::new();
    for (x, weight) in [(1., 1.), (1.5, 0.84375), (2., 0.5), (3., 0.)] {
        evaluate_volumes(Vec3::X * x, false, &[c], &mut out);
        assert_eq!(out.first().map_or(0., |w| w.weight), weight);
    }
    c.volume.curve = VolumeCurve::Linear;
    evaluate_volumes(Vec3::new(2., 2., 1.), false, &[c], &mut out);
    assert!((out[0].weight - (1. - 2_f32.sqrt() / 2.)).abs() < 1e-6);
    evaluate_volumes(Vec3::ZERO, true, &[c], &mut out);
    assert!(out.is_empty());
    c.volume.blend_distance = 0.;
    evaluate_volumes(Vec3::X * 1.01, false, &[c], &mut out);
    assert!(out.is_empty());
}
#[test]
fn scaled_reflected_volumes_reject_shear_and_nonuniform_spheres() {
    let mut out = Vec::new();
    let mut c = volume(Entity::PLACEHOLDER);
    c.volume.shape = VolumeShape::Obb {
        half_extents: Vec3::ONE,
        rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
    };
    c.pose = Affine3A::from_scale(Vec3::new(-2., 1., 1.));
    evaluate_volumes(Vec3::X * 1.8, false, &[c], &mut out);
    assert_eq!(out[0].weight, 1.);
    evaluate_volumes(Vec3::Z * 1.8, false, &[c], &mut out);
    assert!((out[0].weight - 0.648).abs() < 1e-5);
    c.volume.shape = VolumeShape::Sphere { radius: 1. };
    evaluate_volumes(Vec3::ZERO, false, &[c], &mut out);
    assert!(out.is_empty());
    c.pose = Affine3A::from_scale(Vec3::splat(2.));
    evaluate_volumes(Vec3::Z * 3., false, &[c], &mut out);
    assert_eq!(out[0].weight, 0.5);
    c.volume.shape = VolumeShape::Box {
        half_extents: Vec3::ONE,
    };
    c.pose.matrix3.x_axis.y = 0.1;
    evaluate_volumes(Vec3::ZERO, false, &[c], &mut out);
    assert!(out.is_empty());
}
#[test]
fn priority_then_authored_order_then_bits_and_direct_eye_inheritance() {
    let mut world = World::new();
    let mut cs = [(); 4].map(|_| volume(world.spawn_empty().id()));
    cs[0].volume.priority = 4;
    let id = "01234567-89ab-4def-8abc-0123456789ab".parse().unwrap();
    for c in &mut cs[2..] {
        c.order = EntityOrderKey::Authored(id)
    }
    let mut weights = Vec::new();
    evaluate_volumes(Vec3::ZERO, false, &cs, &mut weights);
    assert_eq!(weights[0].entity, cs[0].entity);
    assert_eq!(weights[3].entity, cs[1].entity);
    assert!(weights[1].entity.to_bits() < weights[2].entity.to_bits());
    cs.reverse();
    let mut other = Vec::new();
    evaluate_volumes(Vec3::ZERO, false, &cs, &mut other);
    assert_eq!(weights, other);
    let [eye, mirror, chain] = [(); 3].map(|_| RenderViewId::try_acquire().unwrap());
    let mut views = ViewVolumeWeights::default();
    views.begin(1);
    views.insert(mirror, VolumeObserver::Inherit(eye), vec![]);
    views.insert(chain, VolumeObserver::Inherit(mirror), vec![]);
    views.insert(
        eye,
        VolumeObserver::Eye {
            position: Vec3::ZERO,
            exempt: false,
        },
        weights.clone(),
    );
    assert_eq!(views.get(mirror), weights);
    assert!(views.get(chain).is_empty());
    views.insert(eye, VolumeObserver::Inherit(mirror), vec![]);
    assert!(views.get(mirror).is_empty());
    views.begin(2);
    assert!(views.get(eye).is_empty());
}
#[test]
fn strict_convex_and_footprint_fallbacks() {
    let polygon = |vertices| CameraConfiner {
        bounds: CameraBounds::Convex { vertices },
    };
    let square = vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y];
    assert!(polygon(square.clone()).is_valid());
    for bad in [
        vec![Vec2::ZERO; 65],
        vec![Vec2::ZERO, Vec2::Y, Vec2::X],
        vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::X],
        vec![Vec2::ZERO, Vec2::X, Vec2::X * 2., Vec2::Y],
        vec![Vec2::ZERO, Vec2::ONE, Vec2::Y, Vec2::X],
        vec![Vec2::ZERO, Vec2::X, Vec2::splat(0.2), Vec2::Y],
    ] {
        assert!(!polygon(bad).is_valid())
    }
    let bounds = polygon(square).bounds;
    let (pose, small) = confiner::flat_pose(
        Some(&bounds),
        Affine2::IDENTITY,
        Vec2::splat(0.49),
        Affine2::from_angle(0.7),
        Some(1.),
    );
    assert!(!small);
    assert_eq!(pose.matrix2, Affine2::IDENTITY.matrix2);
    assert!(pose.translation.abs_diff_eq(Vec2::splat(0.49), 1e-6));
    let triangle = polygon(vec![Vec2::ZERO, Vec2::X * 3., Vec2::Y * 6.]).bounds;
    let (pose, small) = confiner::flat_pose(
        Some(&triangle),
        Affine2::IDENTITY,
        Vec2::splat(10.),
        Affine2::IDENTITY,
        None,
    );
    assert!(small);
    assert_eq!(pose.translation, Vec2::new(1., 2.));
}
#[test]
fn arm_intersects_safe_prefix_and_never_slides_sideways() {
    let bounds = CameraBounds::Rect {
        min: Vec2::new(3., -1.),
        max: Vec2::new(5., 1.),
    };
    assert_eq!(bounds.arm(Vec3::ZERO, Vec3::X * 8., 7., 6.), (5., false));
    assert_eq!(bounds.arm(Vec3::ZERO, Vec3::X * 8., 2., 1.), (2., true));
    assert_eq!(bounds.arm(Vec3::ZERO, -Vec3::X * 8., 2., 1.), (0., true));
    assert_eq!(bounds.project_eye(Vec3::Y * 100.), Vec3::new(3., 100., 0.));
    let obb = CameraBounds::Obb {
        center: Vec3::ZERO,
        half_extents: Vec3::new(1., 2., 3.),
        rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
    };
    assert!(
        obb.project_eye(Vec3::X * 10.)
            .abs_diff_eq(Vec3::X * 3., 1e-5)
    );
    assert!((obb.arm(Vec3::ZERO, Vec3::Z * 10., 7., 6.).0 - 1.).abs() < 1e-5);
}
#[test]
#[cfg(any(feature = "3d", not(feature = "2d")))]
fn telephoto_limits_pose_and_controller_conflict() {
    let (camera, settings) = TelephotoRig::preset();
    for f in [17_f32, 18., 24., 30., 31.] {
        assert_eq!(
            TelephotoRig {
                fov_y: f.to_radians(),
                ..settings
            }
            .validate_schema()
            .is_ok(),
            (18.0..=30.).contains(&f)
        )
    }
    assert!((48. * (settings.fov_y * 0.5).tan() - 10.203).abs() < 0.001);
    let mut app = app();
    let w = app.world_mut().unwrap();
    let target = w.spawn(Transform::IDENTITY).id();
    let eye = w
        .spawn((
            camera,
            settings,
            CameraFollowTarget(target),
            SpringArm3d::default(),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let pose = *app.world().get::<Transform>(eye).unwrap();
    let r = Quat::from_rotation_y(settings.yaw) * Quat::from_rotation_x(settings.pitch);
    assert!(
        pose.translation
            .abs_diff_eq(Vec3::Y + r * Vec3::Z * 24., 1e-5)
    );
    assert_eq!(pose.rotation, r);
    app.world_mut()
        .unwrap()
        .entity_mut(eye)
        .insert(CameraLens::default());
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(app.world().get::<Transform>(eye), Some(&pose));
    assert!(
        app.world()
            .resource::<RigDiagnostics>()
            .0
            .contains(&(eye, RigIssue::TelephotoConflict))
    );
}

#[test]
fn seeded_ten_thousand_frame_replay_is_bit_exact_in_both_pipelines() {
    let dt = Duration::from_millis(16);
    let mut states = [(); 4].map(|_| CameraShakeState::default());
    let settings = |shake| CameraShake {
        seed: 317,
        initial_trauma: 1.,
        decay: 0.,
        ..shake
    };
    for frame in 1..=10000_u32 {
        let time = VirtualTime {
            elapsed: dt * frame,
            delta: dt,
            frame: u64::from(frame),
        };
        let flat = settings(CameraShake::flat_2d());
        let pbr = settings(CameraShake::pbr_3d());
        let a = states[0].advance(&flat, &time);
        let b = states[1].advance(&flat, &time);
        assert_eq!(
            a.to_cols_array().map(f32::to_bits),
            b.to_cols_array().map(f32::to_bits)
        );
        let a = states[2].sample_frame(&pbr, time.frame, &time).unwrap();
        let b = states[3].sample_frame(&pbr, time.frame, &time).unwrap();
        assert_eq!(
            a.to_cols_array().map(f32::to_bits),
            b.to_cols_array().map(f32::to_bits)
        );
        assert_eq!(states[2].sample_frame(&pbr, time.frame, &time), Some(a));
    }
}
#[test]
#[cfg(any(feature = "3d", not(feature = "2d")))]
fn directed_grandchild_and_behind_eye_focus_use_unshaken_pose() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let target = w.spawn(Transform::from_xyz(21., 1., 5.)).id();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraShake {
                initial_trauma: 1.,
                ..CameraShake::pbr_3d()
            },
        ))
        .id();
    #[cfg(feature = "3d")]
    w.entity_mut(eye)
        .insert(nara_render_data_3d::DepthOfFieldSettings::default());
    let relay = w
        .spawn((ChildOf(eye), Transform::from_xyz(1., 0., 0.)))
        .id();
    let child = w
        .spawn((ChildOf(relay), Transform::from_xyz(0., 2., 0.)))
        .id();
    w.spawn((
        VirtualCamera::pbr_3d(),
        Transform::from_xyz(20., 0., 0.),
        LensTrack {
            focus_target: Some(target),
        },
    ));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let w = app.world();
    assert_eq!(
        Vec3::from(
            w.resource::<CameraPresentationPoses>()
                .get(child)
                .unwrap()
                .translation
        ),
        Vec3::new(21., 2., 0.)
    );
    assert_eq!(
        w.resource::<ResolvedCameraLenses>()
            .get(eye)
            .unwrap()
            .focus_distance,
        12.
    );
    #[cfg(feature = "3d")]
    assert_eq!(
        w.get::<nara_render_data_3d::DepthOfFieldSettings>(eye)
            .unwrap()
            .focus_distance,
        12.
    );
    assert_eq!(*w.get::<Transform>(eye).unwrap(), Transform::IDENTITY);
    assert_eq!(
        w.get::<GlobalTransform>(eye).unwrap().affine(),
        Affine3A::IDENTITY
    );
}
#[test]
#[cfg(any(feature = "3d", not(feature = "2d")))]
fn telephoto_uses_inherited_target_domain_across_origin_shift() {
    for exempt in [false, true] {
        let mut app = app();
        let w = app.world_mut().unwrap();
        let mut root = w.spawn(Transform::from_xyz(4096., 0., 0.));
        if exempt {
            root.insert(OriginExempt);
        }
        let root = root.id();
        let target = w.spawn((ChildOf(root), Transform::IDENTITY)).id();
        let (camera, settings) = TelephotoRig::preset();
        let eye = w.spawn((camera, settings, CameraFollowTarget(target))).id();
        w.spawn((FloatingOrigin3d, Transform::from_xyz(4096., 0., 0.)));
        app.update_with_delta(Duration::ZERO).unwrap();
        let w = app.world();
        assert_eq!(
            w.resource::<nara_scene::WorldOriginOffset3d>().generation,
            1
        );
        let actual = w.get::<Transform>(eye).unwrap();
        let origin = if exempt { 4096. } else { 0. };
        assert!(actual.translation.abs_diff_eq(
            Vec3::new(origin, 1., 0.) + actual.rotation * Vec3::Z * 24.,
            0.001
        ));
    }
}
#[test]
fn dead_origin_keeps_its_last_known_domain() {
    let poses = nara_scene::WorldOriginRebasePoses3d::default();
    let mut w = World::new();
    let e = w.spawn_empty().id();
    w.despawn(e);
    for exempt in [true, false] {
        let origin = crate::blend::EntityOrigin::with_domain(e, exempt);
        let delta = Vec3::X * 4096.;
        assert_eq!(
            origin.translate(delta, &poses, -delta),
            if exempt { delta } else { Vec3::ZERO }
        )
    }
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn published_view_weights_use_directed_unshaken_eyes_and_expire() {
    use nara_render_frame::{CameraViewIdentity, view_values::MergedCameraViews};
    let mut app = app();
    let w = app.world_mut().unwrap();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraShake {
                initial_trauma: 1.,
                max_translation: Vec3::splat(100.),
                ..CameraShake::pbr_3d()
            },
        ))
        .id();
    let target = Transform::from_xyz(70., 0., 1.);
    w.spawn((VirtualCamera::pbr_3d(), target));
    let v = w
        .spawn((
            AtmosphereVolume {
                blend_distance: 0.,
                ..Default::default()
            },
            target,
        ))
        .id();
    let exempt = w.spawn((OriginExempt, Transform::IDENTITY)).id();
    w.spawn((ChildOf(exempt), AtmosphereVolume::default(), target));
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let w = app.world_mut().unwrap();
    let id =
        CameraViewIdentity::acquire(w.get_mut::<CameraViewIdentity<Camera>>(eye).unwrap()).unwrap();
    let mirror = id.subview(1);
    let chain = id.subview(2);
    let other = id.subview(3);
    let mut frame = w.resource_mut::<MergedCameraViews>();
    frame.generation = 123;
    frame.cameras = vec![(mirror, eye), (chain, eye), (id, eye), (other, eye)];
    w.resource_mut::<ViewVolumeObservers>().0.extend([
        (mirror, VolumeObserver::Inherit(id)),
        (chain, VolumeObserver::Inherit(mirror)),
    ]);
    w.run_system_cached(crate::volumes::publish_weights)
        .unwrap();
    let weights = w.resource::<ViewVolumeWeights>();
    assert_eq!(weights.generation(), 123);
    assert_eq!(
        weights.get(id),
        &[nara_render_data::VolumeWeight {
            entity: v,
            priority: 0,
            weight: 1.
        }]
    );
    assert_eq!(weights.get(mirror), weights.get(id));
    assert!(weights.get(other).is_empty() && weights.get(chain).is_empty());
    w.despawn(v);
    w.resource_mut::<MergedCameraViews>().generation += 1;
    w.run_system_cached(crate::volumes::publish_weights)
        .unwrap();
    assert!(w.resource::<ViewVolumeWeights>().get(id).is_empty());
}
#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn confined_director_checks_endpoint_and_shake_without_changing_canonical_pose() {
    use nara_render_data::{CameraShotOverrides, ShotOverride};
    let mut app = app();
    let w = app.world_mut().unwrap();
    let canonical = Transform::from_xyz(12., 0., 0.);
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            canonical,
            CameraBrain::default(),
            CameraConfiner::default(),
            CameraShake {
                initial_trauma: 1.,
                max_translation: Vec3::splat(100.),
                ..CameraShake::pbr_3d()
            },
        ))
        .id();
    w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(20., 4., -7.)));
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let w = app.world();
    assert_eq!(w.get::<Transform>(eye), Some(&canonical));
    let presented = w.resource::<CameraPresentationPoses>().get(eye).unwrap();
    assert_eq!(Vec3::from(presented.translation), Vec3::new(1., 4., -1.));
    let Some(ShotOverride::Pbr {
        world_from_camera,
        local_offset: Some(shake),
        ..
    }) = w.resource::<CameraShotOverrides>().get(eye)
    else {
        panic!("missing PBR shake")
    };
    let final_eye = (*world_from_camera * *shake).w_axis;
    assert!(final_eye.x.abs() <= 1.00001 && final_eye.z.abs() <= 1.00001);
}
#[test]
fn orthographic_mode_switch_and_shear_preserve_endpoints() {
    let perspective = CameraProjection::default();
    let ortho = CameraProjection::Orthographic {
        height: 10.,
        zoom: 2.,
        near: 0.1,
        far: 10.,
    };
    let mut pose = Affine3A::IDENTITY;
    pose.matrix3.y_axis.x = 0.5;
    let a = CameraShot::new(pose, perspective);
    let b = CameraShot::new(Affine3A::from_translation(Vec3::X * 10.), ortho);
    let mid = CameraShot::mix(a, b, 0.5);
    assert_eq!(mid.projection, perspective);
    assert_eq!(mid.pose.pbr().unwrap().matrix3, pose.matrix3);
    assert_eq!(mid.pose.pbr().unwrap().translation.x, 5.);
    assert_eq!(CameraShot::mix(a, b, 1.), b);
}
#[cfg(not(any(feature = "2d", feature = "3d")))]
#[test]
fn headless_flat_view_tracks_mixed_extrema_and_snap_without_canonical_drift() {
    use nara_render_data::{CameraShotOverrides, ShotOverride};
    let mut app = app();
    let w = app.world_mut().unwrap();
    let stationary = w.spawn((OriginExempt, Transform::from_xy(4100., 0.))).id();
    let middle = w.spawn((OriginExempt, Transform::from_xy(4110., 0.))).id();
    let moving = w.spawn(Transform::from_xy(4120., 0.)).id();
    let mut camera = Camera::flat_2d();
    camera.viewport = nara_core::ViewportRect::new(0, 0, 100, 100);
    let eye = w
        .spawn((
            camera,
            CameraFollow::default().with_pixel_snap(1.),
            CameraTargetGroup(vec![stationary, middle, moving]),
            CameraBrain::default(),
        ))
        .id();
    let center = |a: &App| {
        let Some(ShotOverride::Flat(mapping)) =
            a.world().resource::<CameraShotOverrides>().get(eye)
        else {
            panic!("missing flat mapping")
        };
        mapping.clip_to_world(Vec2::ZERO)
    };
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(center(&app).abs_diff_eq(Vec2::X * 4110., 0.001));
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(4096., 0.)));
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let shot = app
        .world()
        .get::<CameraBrain>(eye)
        .unwrap()
        .current_shot()
        .unwrap();
    assert_eq!(shot.pose.flat().unwrap().translation, Vec2::X * 2067.);
    app.update_display_boundary(true).unwrap();
    assert!(center(&app).abs_diff_eq(Vec2::X * 2067., 0.001));
    assert_eq!(
        app.world().get::<Transform>(eye).unwrap().translation,
        -Vec3::X * 4096.
    );
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn strict_camera_schedules_have_no_ambiguities() {
    use nara_app::CoreStage;
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings, ScheduleLabel};
    let mut app = app();
    for label in [
        CoreStage::First.intern(),
        CoreStage::FixedUpdate.intern(),
        CoreStage::PostUpdate.intern(),
        CoreStage::Extract.intern(),
        nara_scene::WorldOriginRebase.intern(),
    ] {
        app.set_schedule_build_settings(
            label,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
        let report = app.inspect_schedule(label).unwrap();
        assert!(report.ambiguities.is_empty(), "{report:#?}");
    }
    app.update_with_delta(Duration::from_millis(20)).unwrap();
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn replacing_a_physical_camera_discards_the_old_director_history() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let camera = w.spawn((Camera::pbr_3d(), CameraBrain::default())).id();
    let first = w.spawn(VirtualCamera::pbr_3d()).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    assert_eq!(w.get::<CameraBrain>(camera).unwrap().active(), Some(first));
    w.entity_mut(camera)
        .remove::<Camera>()
        .insert(Camera::pbr_3d());
    let second = w
        .spawn((
            VirtualCamera {
                priority: 2,
                ..VirtualCamera::pbr_3d()
            },
            Transform::from_xyz(20., 0., 0.),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let brain = app.world().get::<CameraBrain>(camera).unwrap();
    assert_eq!(brain.active(), Some(second));
    assert!(brain.transition().is_none());
    assert_eq!(
        brain
            .current_shot()
            .unwrap()
            .pose
            .pbr()
            .unwrap()
            .translation
            .x,
        20.
    );
    app.world_mut()
        .unwrap()
        .entity_mut(camera)
        .remove::<Camera>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .get::<CameraBrain>(camera)
            .unwrap()
            .current_shot()
            .is_none()
    );
}

#[test]
fn persisted_camera_and_volume_tags_round_trip_in_contract_order() {
    use nara_reflect::SchemaValue;
    fn check<T: SchemaValue + nara_reflect::PostcardField + PartialEq + std::fmt::Debug>(
        variants: &[T],
    ) {
        for (tag, value) in variants.iter().enumerate() {
            let bytes = value.encode_value_postcard().unwrap();
            assert_eq!(bytes[0] as usize, tag);
            assert_eq!(&T::decode_value_postcard(&bytes).unwrap(), value);
        }
    }
    check(&[ShotKind::Flat2d, ShotKind::Pbr3d]);
    check(&[VolumeCurve::Linear, VolumeCurve::Smoothstep]);
    check(&[
        VolumeShape::Box {
            half_extents: Vec3::ONE,
        },
        VolumeShape::Sphere { radius: 1. },
        VolumeShape::Obb {
            half_extents: Vec3::ONE,
            rotation: Quat::IDENTITY,
        },
    ]);
    check(&[
        CameraConfiner::default().bounds,
        CameraBounds::Obb {
            center: Vec3::ZERO,
            half_extents: Vec3::ONE,
            rotation: Quat::IDENTITY,
        },
        CameraBounds::Convex {
            vertices: vec![Vec2::ZERO, Vec2::X, Vec2::Y],
        },
    ]);
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn telephoto_returns_from_a_cut_to_the_confined_eye_and_rejects_bad_edits() {
    let mut app = app();
    let w = app.world_mut().unwrap();
    let target = w.spawn(Transform::IDENTITY).id();
    let (camera, rig) = TelephotoRig::preset();
    let eye = w
        .spawn((
            camera,
            rig,
            CameraFollowTarget(target),
            CameraConfiner::default(),
            CameraBrain::default().with_default_blend(0., nara_scene::Easing::Linear),
        ))
        .id();
    let vcam = w
        .spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(-50., 0., 0.)))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    assert_eq!(w.get::<CameraBrain>(eye).unwrap().active(), Some(vcam));
    let physical = *w.get::<Transform>(eye).unwrap();
    assert_eq!(physical.translation.x, 1.);
    assert_eq!(physical.translation.z, 1.);
    w.get_mut::<VirtualCamera>(vcam).unwrap().enabled = false;
    w.get_mut::<TelephotoRig>(eye).unwrap().fov_y = 31_f32.to_radians();
    w.get_mut::<Transform>(target).unwrap().translation = -Vec3::X * 100.;
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    let w = app.world();
    let brain = w.get::<CameraBrain>(eye).unwrap();
    assert_eq!(brain.active(), None);
    assert_eq!(
        brain
            .current_shot()
            .unwrap()
            .pose
            .pbr()
            .unwrap()
            .translation,
        physical.affine().translation
    );
    assert_eq!(*w.get::<Transform>(eye).unwrap(), physical);
    assert_eq!(w.get::<Camera>(eye).unwrap().projection, camera.projection);
    assert!(
        w.resource::<RigDiagnostics>()
            .0
            .contains(&(eye, RigIssue::InvalidTelephoto))
    );
}

#[cfg(not(feature = "3d"))]
#[test]
fn flat_only_pipeline_rejects_pbr_before_exact_step_writes_or_listener_publication() {
    use nara_scene::spatial::{AudioListener3d, AudioListenerPoses3d, GlobalTransform, Transform};
    let mut app = app();
    let w = app.world_mut().unwrap();
    // In the CPU suite install the same mask that FlatViewPlugin registers in a 2d build.
    #[cfg(not(feature = "2d"))]
    w.init_resource::<nara_render_data::CameraPipelines>();
    w.resource_mut::<nara_render_data::CameraPipelines>()
        .register(Camera::flat_2d().kind());
    let target = w.spawn(Transform::IDENTITY).id();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            AudioListener3d,
            CameraFollowTarget(target),
            SpringArm3d::default(),
        ))
        .id();
    w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(20., 0., 0.)));
    assert!(app.step_fixed(Duration::from_millis(16)).is_err());
    let w = app.world();
    assert_eq!(w.get::<Transform>(eye).unwrap().translation, Vec3::ZERO);
    assert!(w.get::<CameraBrain>(eye).unwrap().active().is_none());
    assert!(w.resource::<CameraPresentationPoses>().get(eye).is_none());
    assert_eq!(
        w.resource::<AudioListenerPoses3d>()
            .resolve(eye, w.get::<GlobalTransform>(eye).unwrap())
            .translation(),
        Vec3::ZERO
    );
}

#[test]
fn near_orthogonal_obb_uses_true_inverse_even_when_reflected() {
    let mut c = volume(Entity::PLACEHOLDER);
    c.volume.shape = VolumeShape::Obb {
        half_extents: Vec3::ONE,
        rotation: Quat::IDENTITY,
    };
    c.volume.blend_distance = 0.;
    let mut out = Vec::new();
    for sign in [-1., 1.] {
        c.pose.matrix3.x_axis.x = sign;
        c.pose.matrix3.y_axis.x = 8e-6;
        evaluate_volumes(Vec3::new(1.000004, 0.75, 0.), false, &[c], &mut out);
        assert_eq!(out[0].weight, 1.);
        evaluate_volumes(Vec3::new(1.000008, 0.75, 0.), false, &[c], &mut out);
        assert!(out.is_empty());
    }
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[path = "audit.rs"]
mod audit;

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn singular_confined_camera_discards_only_shake_translation() {
    let (offset, _) = confined_shake(Vec3::new(1., 0., 1.));
    assert_eq!(offset, Vec3::ZERO);
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
#[test]
fn small_invertible_camera_corrects_shake_to_the_confiner_boundary() {
    let (offset, eye) = confined_shake(Vec3::splat(0.001));
    assert_ne!(offset, Vec3::ZERO);
    assert!((eye.x - 1.).abs() < 1e-5, "{eye:?}");
}

#[cfg(any(feature = "3d", not(feature = "2d")))]
fn confined_shake(scale: Vec3) -> (Vec3, Vec3) {
    use nara_render_data::{CameraShotOverrides, ShotOverride};
    let mut app = app();
    let mut pose = Transform::from_xyz(12., 0., 0.);
    pose.scale = scale;
    let eye = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            pose,
            CameraConfiner::default(),
            CameraShake {
                initial_trauma: 1.,
                max_translation: Vec3::splat(100.),
                ..CameraShake::pbr_3d()
            },
        ))
        .id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let Some(ShotOverride::Pbr {
        world_from_camera,
        local_offset: Some(shake),
        ..
    }) = app.world().resource::<CameraShotOverrides>().get(eye)
    else {
        panic!("missing PBR shake")
    };
    assert!(shake.is_finite());
    (
        shake.w_axis.truncate(),
        (*world_from_camera * *shake).w_axis.truncate(),
    )
}

#[path = "rollback.rs"]
mod rollback;

#[test]
fn rotated_box_and_oblique_obb_use_world_distance() {
    let mut c = volume(Entity::PLACEHOLDER);
    let mut out = Vec::new();
    c.volume.curve = VolumeCurve::Linear;
    c.pose = Affine3A::from_scale_rotation_translation(
        Vec3::new(2., 1., 1.),
        Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        Vec3::ZERO,
    );
    evaluate_volumes(Vec3::Y * 1.5, false, &[c], &mut out);
    assert_eq!(out[0].weight, 1.);
    evaluate_volumes(Vec3::X * 1.5, false, &[c], &mut out);
    assert!((out[0].weight - 0.75).abs() < 1e-5);
    let rotation = Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
    c.volume.shape = VolumeShape::Obb {
        half_extents: Vec3::ONE,
        rotation,
    };
    let face = c.pose.transform_point3(rotation * Vec3::X);
    let normal = Vec3::new(-1., 0.5, 0.).normalize();
    evaluate_volumes(face + normal, false, &[c], &mut out);
    assert!((out[0].weight - 0.5).abs() < 1e-5);
}

#[test]
fn shake_phase_rewinds_and_only_advances_once_per_frame() {
    let mut state = CameraShakeState::default();
    let settings = CameraShake {
        initial_trauma: 1.,
        decay: 0.,
        ..CameraShake::flat_2d()
    };
    let mut time = VirtualTime {
        frame: 1,
        elapsed: Duration::from_secs(23),
        delta: Duration::from_millis(50),
    };
    let first = state.advance(&settings, &time);
    assert_eq!(first, state.advance(&settings, &time));
    assert_eq!(state.elapsed(), 0.05);
    state.reset();
    assert_eq!(state.elapsed(), 0.);
    state.impulse(1.);
    time.frame += 1;
    assert_eq!(first, state.advance(&settings, &time));
    state.clear(&settings);
    assert_eq!(state.elapsed(), 0.);
}

#[test]
fn lensless_blend_derives_source_fov_and_mode_switch_holds_optics() {
    let p = CameraProjection::Perspective {
        fov_y: 1.2,
        near: 0.1,
        far: None,
    };
    let a = CameraShot::new(Affine3A::IDENTITY, p);
    let lens = CameraLens {
        focal_length_mm: 120.,
        focus_distance: 48.,
        ..Default::default()
    };
    let b = a.with_lens(lens);
    let initial = CameraShot::mix(a, b, 1e-5).lens.unwrap();
    assert!((initial.fov_y() - 1.2).abs() < 0.001);
    assert!((initial.focus_distance - 12.).abs() < 0.001);
    let o = CameraShot::new(
        Affine3A::IDENTITY,
        CameraProjection::Orthographic {
            height: 2.,
            zoom: 1.,
            near: 0.1,
            far: 100.,
        },
    )
    .with_lens(CameraLens::default());
    for (from, to) in [(b, o), (o, b)] {
        let mid = CameraShot::mix(from, to, 0.5);
        assert_eq!(mid.projection, from.projection);
        assert_eq!(mid.lens, from.lens);
        assert_eq!(CameraShot::mix(from, to, 1.), to);
    }
}

#[test]
fn confiner_clips_a_large_finite_arm_along_its_ray() {
    let bounds = CameraBounds::Rect {
        min: Vec2::new(3., -1.),
        max: Vec2::new(5., 1.),
    };
    assert_eq!(
        bounds.arm(Vec3::ZERO, Vec3::X * 1e20, 1e20, 1e20),
        (5., false)
    );
}
